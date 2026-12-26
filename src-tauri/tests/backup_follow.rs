//! Rows deleted or changed through foreign keys are in the
//! backup with the rows the change names, and a restore puts every table back row by row as it
//! was. PostgreSQL, MySQL, SQLite (the servers from the test environment variables).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::disallowed_methods)]

mod backup_common;

use backup_common::*;
use db_client_lib::backup::before::{Choice, Mode, Why};
use db_client_lib::backup::model::Entry;
use db_client_lib::commands::backup::{agent_covered, backup_plan_rows_in, before_agent};
use db_client_lib::commands::edit::{save_with, SaveGroup};
use db_client_lib::drivers::{DbKind, TableRef};
use db_client_lib::edit::{CellValue, Change, EditValue, SetValue};
use db_client_lib::error::DbError;
use db_client_lib::value::Cell;

const KINDS: [DbKind; 3] = [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql];

/// The MySQL server as root: with binary logging on, only it may create triggers.
async fn mysql_root(env: &Env) -> Option<String> {
    let (mut cfg, _) = mysql_from_env()?;
    let Some(root) = std::env::var("TEST_MYSQL_ROOT_URL").ok().filter(|u| !u.is_empty()) else {
        skipped("backup_follow", "needs TEST_MYSQL_ROOT_URL (creating triggers needs root)");
        return None;
    };
    let opts = mysql_async::Opts::from_url(root.split_once('?').unwrap_or((&root, "")).0).ok()?;
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some("dbclient".into());
    Some(env.add(cfg, opts.pass().map(str::to_owned)).await)
}

async fn open(env: &Env, kind: DbKind) -> Option<String> {
    let cfg = match kind {
        DbKind::Sqlite => return Some(env.sqlite_conn().await),
        DbKind::Postgres => pg_from_env(),
        _ => mysql_from_env(),
    };
    match cfg {
        Some((c, p)) => Some(env.add(c, p).await),
        None => {
            skipped("backup_follow", &format!("no {kind:?} server in the environment"));
            None
        }
    }
}

/// Tables of one test: names with a random part (the servers are shared), dropped at the end.
struct Set<'a> {
    tab: &'a Tab<'a>,
    kind: DbKind,
    names: Vec<String>,
}

impl<'a> Set<'a> {
    fn new(tab: &'a Tab<'a>, kind: DbKind) -> Self {
        Set { tab, kind, names: Vec::new() }
    }
    /// `body`: the columns, `@x` for the table named `x` of this set.
    fn name(&mut self, short_name: &str) -> String {
        let n = format!("n115_{short_name}_{}", short());
        self.names.push(n.clone());
        n
    }
    async fn create(&self, name: &str, body: &str) {
        let eng = if self.kind == DbKind::Mysql { " ENGINE=InnoDB" } else { "" };
        self.tab.ok(&format!("CREATE TABLE {name} ({body}){eng}")).await;
    }
    async fn all(&self) -> Vec<(String, Vec<Vec<String>>)> {
        let mut out = Vec::new();
        for n in &self.names {
            let mut rows = self.tab.rows(&format!("SELECT * FROM {n}")).await;
            // Long values by their start and length (readable failures).
            for c in rows.iter_mut().flatten().filter(|c| c.len() > 60) {
                *c = format!("{}…{}", &c[..10], c.len());
            }
            rows.sort();
            out.push((n.clone(), rows));
        }
        out
    }
    async fn drop(&self) {
        if self.kind == DbKind::Mysql {
            self.tab.ok("SET foreign_key_checks = 0").await;
        }
        for n in &self.names {
            let cascade = if self.kind == DbKind::Postgres { " CASCADE" } else { "" };
            if self.kind == DbKind::Sqlite {
                self.tab.ok("PRAGMA foreign_keys = OFF").await;
            }
            self.tab.ok(&format!("DROP TABLE IF EXISTS {n}{cascade}")).await;
        }
        if self.kind == DbKind::Sqlite {
            self.tab.ok("PRAGMA foreign_keys = ON").await;
        }
        if self.kind == DbKind::Mysql {
            self.tab.ok("SET foreign_key_checks = 1").await;
        }
    }
}

/// Restores the newest backup and checks every table is as it was, then undoes the restore
/// and checks every table is as the change left it.
async fn restore_is_exact(env: &Env, id: &str, set: &Set<'_>, before: &[(String, Vec<Vec<String>>)], what: &str) -> Entry {
    let changed = set.all().await;
    println!("{what}: {changed:?}");
    assert_ne!(changed, before, "{what}: the change changed nothing");
    let e = env.last(id);
    let o = env.restore(&env.request(id, &e)).await;
    assert_eq!(set.all().await, before, "{what}: not as before after the restore");
    let undone = env.undo(id, o.before_id.as_deref().unwrap()).await;
    assert_eq!(set.all().await, changed, "{what}: not as the change left it after undoing the restore {undone:?}");
    env.restore(&env.request(id, &e)).await;
    assert_eq!(set.all().await, before, "{what}: second restore");
    e
}

/// The change set a key and other columns, so a row under its new key may be someone else's:
/// it stays as a new one. With new rows to go it does only where the whole table is in the
/// backup: never in a table of which it has some rows. Both ways, each undone; every row of
/// `before` is back either way.
async fn restore_keeps_moved_rows(env: &Env, id: &str, set: &Set<'_>, before: &[(String, Vec<Vec<String>>)], what: &str, kept: u64) -> Entry {
    let changed = set.all().await;
    assert_ne!(changed, before, "{what}: the change changed nothing");
    let e = env.last(id);
    let mut req = env.request(id, &e);
    let p = env.preview(&req).await;
    assert_eq!(p.tables.iter().map(|t| t.keys_kept.unwrap_or(0)).sum::<u64>(), kept, "{what}: said to stay");
    let o = env.restore(&req).await;
    let now = set.all().await;
    for ((t, x), (_, y)) in before.iter().zip(&now) {
        assert!(x.iter().all(|r| y.contains(r)), "{what}: {t} lacks rows of the backup: {y:?}");
    }
    let count = |d: &[(String, Vec<Vec<String>>)]| d.iter().map(|(_, r)| r.len() as u64).sum::<u64>();
    assert_eq!(count(&now), count(before) + kept, "{what}: only the rows said to stay did: {now:?}");
    env.undo(id, o.before_id.as_deref().unwrap()).await;
    assert_eq!(set.all().await, changed, "{what}: undone, new rows kept");
    req.delete_new_rows = true;
    let expect: Vec<_> = before.iter().zip(&now).map(|(b, n)| if p.tables.iter().any(|t| t.partial.is_some() && b.0.contains(&t.name)) { n.clone() } else { b.clone() }).collect();
    req.confirm_rows = Some(db_client_lib::backup::restore::rows_to_delete(&env.preview(&req).await));
    assert_eq!(req.confirm_rows, Some(count(&now) - count(&expect)), "{what}");
    let o = env.restore(&req).await;
    assert_eq!(set.all().await, expect, "{what}: new rows gone");
    env.undo(id, o.before_id.as_deref().unwrap()).await;
    assert_eq!(set.all().await, changed, "{what}: undone, new rows gone");
    e
}

fn table(kind: DbKind, name: &str) -> TableRef {
    TableRef {
        database: if kind == DbKind::Sqlite { "main".into() } else { "dbclient".into() },
        schema: (kind == DbKind::Postgres).then(|| "public".into()),
        name: name.into(),
    }
}

fn key(v: &str) -> Vec<CellValue> {
    vec![CellValue { column: "id".into(), value: Cell::Text(v.into()) }]
}

async fn grid(env: &Env, tab: &Tab<'_>, kind: DbKind, name: &str, changes: Vec<Change>, choice: Choice) -> Result<(), DbError> {
    save_with(&env.state, &tab.sid, &table(kind, name), &changes, false, None, choice).await.map(|_| ())
}

#[tokio::test]
async fn same_table() {
    for kind in KINDS {
        let env = Env::new();
        let Some(id) = open(&env, kind).await else { continue };
        let tab = env.tab(&id).await;
        for (action, sql, rows) in [
            ("ON DELETE CASCADE", "DELETE FROM @ WHERE id = 1", 3),
            ("ON DELETE SET NULL", "DELETE FROM @ WHERE id = 1", 2),
            ("ON UPDATE CASCADE", "UPDATE @ SET id = 100 WHERE id = 1", 2),
            ("ON UPDATE SET NULL", "UPDATE @ SET id = id + 99 WHERE v = 'root'", 2),
            ("ON DELETE CASCADE ON UPDATE CASCADE", "UPDATE @ AS x SET v = 'moved', id = x.id + 50 WHERE x.id > 0", 6),
        ] {
            if kind == DbKind::Mysql && sql.contains(" AS x") {
                continue;
            }
            let mut set = Set::new(&tab, kind);
            let t = set.name("self");
            set.create(&t, &format!("id INTEGER PRIMARY KEY, p INTEGER, v VARCHAR(20), FOREIGN KEY (p) REFERENCES {t}(id) {action}")).await;
            tab.ok(&format!("INSERT INTO {t} VALUES (7,NULL,'root2'),(3,7,'x')")).await;
            tab.ok(&format!("INSERT INTO {t} VALUES (1,NULL,'root')")).await;
            tab.ok(&format!("INSERT INTO {t} VALUES (2,1,'child')")).await;
            tab.ok(&format!("INSERT INTO {t} VALUES (0,2,'grandchild'),(4,NULL,'other')")).await;
            let before = set.all().await;
            let what = format!("{kind:?} {action}");
            let sql = sql.replace('@', &t);
            let r = tab.run_backup(&sql, Choice::Auto).await;
            if kind == DbKind::Mysql && action.starts_with("ON UPDATE") {
                // InnoDB refuses an ON UPDATE action on the same table: nothing changed, no
                // backup left.
                assert!(r.is_err(), "{what}");
                assert_eq!(set.all().await, before, "{what}");
                assert!(env.list(&id).iter().all(|e| !e.tables.iter().any(|x| x.name == t)), "{what}");
            } else {
                r.unwrap_or_else(|e| panic!("{what}: {e}"));
                // The last one sets `v` too: the five rows stay under their new keys.
                let e = if sql.contains("v = 'moved'") {
                    restore_keeps_moved_rows(&env, &id, &set, &before, &what, 5).await
                } else {
                    restore_is_exact(&env, &id, &set, &before, &what).await
                };
                assert!(e.tables.iter().all(|x| x.partial), "{what}: only the rows");
                assert_eq!(e.tables[0].rows, rows, "{what}: only the rows the change reaches");
            }
            set.drop().await;
        }
    }
}

/// Self-references, a child table, a grandchild and a SET NULL table from a grid delete.
#[tokio::test]
async fn grid_delete_takes_children() {
    for kind in KINDS {
        let env = Env::new();
        let Some(id) = open(&env, kind).await else { continue };
        let tab = env.tab(&id).await;
        let mut set = Set::new(&tab, kind);
        let (par, child, grand, log) = (set.name("par"), set.name("child"), set.name("grand"), set.name("log"));
        set.create(&par, &format!("id INTEGER PRIMARY KEY, p INTEGER, v VARCHAR(20), FOREIGN KEY (p) REFERENCES {par}(id) ON DELETE CASCADE")).await;
        set.create(&child, &format!("id INTEGER PRIMARY KEY, par INTEGER, v VARCHAR(20), FOREIGN KEY (par) REFERENCES {par}(id) ON DELETE CASCADE")).await;
        set.create(&grand, &format!("id INTEGER PRIMARY KEY, c INTEGER, FOREIGN KEY (c) REFERENCES {child}(id) ON DELETE CASCADE")).await;
        set.create(&log, &format!("id INTEGER PRIMARY KEY, c INTEGER, FOREIGN KEY (c) REFERENCES {child}(id) ON DELETE SET NULL")).await;
        tab.ok(&format!("INSERT INTO {par} VALUES (1,NULL,'root')")).await;
        tab.ok(&format!("INSERT INTO {par} VALUES (2,1,'child'),(3,NULL,'other')")).await;
        tab.ok(&format!("INSERT INTO {child} VALUES (10,1,'a'),(11,2,'b'),(12,3,'c')")).await;
        tab.ok(&format!("INSERT INTO {grand} VALUES (20,10),(21,11),(22,12)")).await;
        tab.ok(&format!("INSERT INTO {log} VALUES (30,10),(31,12),(32,NULL)")).await;
        let before = set.all().await;
        let group = SaveGroup { table: table(kind, &par), key: None, changes: vec![Change::Delete { key: key("1") }] };
        // What the preview says: 1 other row here, 2 + 2 deleted, 1 changed.
        let plan = &backup_plan_rows_in(&env.state, &tab.sid, None, std::slice::from_ref(&group)).await.unwrap()[0];
        assert_eq!(set.all().await, before, "a preview changes nothing");
        let counts: Vec<(String, bool, Option<u64>, Option<u64>)> =
            plan.tables.iter().map(|t| (t.name.clone(), t.cascade, t.reached.and_then(|r| r.deleted), t.reached.and_then(|r| r.updated))).collect();
        assert_eq!(
            counts,
            [(par.clone(), false, Some(1), Some(0)), (child.clone(), true, Some(2), Some(0)), (grand.clone(), true, Some(2), Some(0)), (log.clone(), true, Some(0), Some(1))],
            "{kind:?}"
        );
        grid(&env, &tab, kind, &par, vec![Change::Delete { key: key("1") }], Choice::Auto).await.unwrap_or_else(|e| panic!("{kind:?} {e} {:?}", e.data));
        assert_eq!(tab.rows(&format!("SELECT id FROM {child}")).await, [["12"]]);
        restore_is_exact(&env, &id, &set, &before, &format!("grid delete {kind:?}")).await;
        // The same from the query editor: the confirmation's counts.
        let sql = format!("DELETE FROM {par} WHERE id = 1");
        let plan = &env.plan(&tab, std::slice::from_ref(&sql)).await[0];
        assert_eq!(plan.mode, Mode::Rows);
        assert_eq!(plan.tables.iter().map(|t| (t.reached.and_then(|r| r.deleted), t.reached.and_then(|r| r.updated))).collect::<Vec<_>>(), [(Some(1), Some(0)), (Some(2), Some(0)), (Some(2), Some(0)), (Some(0), Some(1))]);
        tab.run_backup(&sql, Choice::Auto).await.unwrap();
        restore_is_exact(&env, &id, &set, &before, &format!("DELETE {kind:?}")).await;
        // Nothing points at the column: the row alone, no other table named or read.
        let plan = &env.plan(&tab, &[format!("UPDATE {par} SET v = 'x' WHERE id = 1")]).await[0];
        assert_eq!((plan.mode, plan.tables.len()), (Mode::Rows, 1));
        assert!(plan.job.as_ref().unwrap().graph.is_none());
        set.drop().await;
    }
}

/// The key of a row edited in the grid, foreign keys cascading: the rows get their old keys
/// back, rows added since stay.
#[tokio::test]
async fn grid_key_change() {
    for kind in KINDS {
        let env = Env::new();
        let Some(id) = open(&env, kind).await else { continue };
        let tab = env.tab(&id).await;
        let mut set = Set::new(&tab, kind);
        let (par, child, plain) = (set.name("par"), set.name("child"), set.name("plain"));
        set.create(&par, "id INTEGER PRIMARY KEY, v VARCHAR(20) UNIQUE").await;
        // The child's own key holds the reference.
        set.create(&child, &format!("par INTEGER, n INTEGER, PRIMARY KEY (par, n), FOREIGN KEY (par) REFERENCES {par}(id) ON UPDATE CASCADE")).await;
        set.create(&plain, "id INTEGER PRIMARY KEY, v VARCHAR(20) UNIQUE").await;
        for t in [&par, &plain] {
            tab.ok(&format!("INSERT INTO {t} VALUES (1,'a'),(2,'b'),(3,'c')")).await;
        }
        tab.ok(&format!("INSERT INTO {child} VALUES (1,1),(1,2),(2,1)")).await;
        let before = set.all().await;
        for t in [&par, &plain] {
            let set_id = |v: &str| vec![SetValue { column: "id".into(), value: EditValue::Text(v.into()) }];
            // 1 → 9, then 2 → 1: the place just freed.
            let ch = vec![Change::Update { key: key("1"), old: vec![], set: set_id("9") }, Change::Update { key: key("2"), old: vec![], set: set_id("1") }];
            grid(&env, &tab, kind, t, ch, Choice::Auto).await.unwrap_or_else(|e| panic!("{kind:?} {e}"));
            restore_is_exact(&env, &id, &set, &before, &format!("key change {kind:?} {t}")).await;
        }
        set.drop().await;
    }
}

#[tokio::test]
async fn levels_and_circles() {
    for kind in KINDS {
        let env = Env::new();
        let Some(id) = open(&env, kind).await else { continue };
        let tab = env.tab(&id).await;
        // A → B → C, the last one by a unique column that isn't the key.
        let mut set = Set::new(&tab, kind);
        let (a, b, c) = (set.name("a"), set.name("b"), set.name("c"));
        set.create(&a, "id INTEGER PRIMARY KEY, v VARCHAR(20)").await;
        set.create(&b, &format!("id INTEGER PRIMARY KEY, a INTEGER NOT NULL, code VARCHAR(10) UNIQUE, FOREIGN KEY (a) REFERENCES {a}(id) ON DELETE CASCADE ON UPDATE CASCADE")).await;
        set.create(&c, &format!("id INTEGER PRIMARY KEY, code VARCHAR(10), FOREIGN KEY (code) REFERENCES {b}(code) ON DELETE SET NULL ON UPDATE CASCADE")).await;
        tab.ok(&format!("INSERT INTO {a} VALUES (1,'one'),(2,'two')")).await;
        tab.ok(&format!("INSERT INTO {b} VALUES (10,1,'x'),(11,1,'y'),(12,2,'z')")).await;
        tab.ok(&format!("INSERT INTO {c} VALUES (20,'x'),(21,'z'),(22,NULL),(23,'y')")).await;
        let before = set.all().await;
        for sql in [format!("DELETE FROM {a} WHERE v = 'one'"), format!("UPDATE {b} SET code = 'q' WHERE id = 10"), format!("UPDATE {a} SET id = 5 WHERE id = 1")] {
            tab.run_backup(&sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{kind:?} {sql}: {e}"));
            restore_is_exact(&env, &id, &set, &before, &format!("{kind:?} {sql}")).await;
        }
        set.drop().await;

        // A → B → A: rows that point at each other.
        let mut set = Set::new(&tab, kind);
        let (a, b) = (set.name("ca"), set.name("cb"));
        if kind == DbKind::Sqlite {
            set.create(&a, &format!("id INTEGER PRIMARY KEY, b INTEGER, FOREIGN KEY (b) REFERENCES {b}(id) ON DELETE CASCADE")).await;
        } else {
            set.create(&a, "id INTEGER PRIMARY KEY, b INTEGER").await;
        }
        set.create(&b, &format!("id INTEGER PRIMARY KEY, a INTEGER, FOREIGN KEY (a) REFERENCES {a}(id) ON DELETE CASCADE")).await;
        if kind != DbKind::Sqlite {
            tab.ok(&format!("ALTER TABLE {a} ADD FOREIGN KEY (b) REFERENCES {b}(id) ON DELETE CASCADE")).await;
        }
        tab.ok(&format!("INSERT INTO {a} VALUES (1,NULL),(2,NULL),(3,NULL)")).await;
        tab.ok(&format!("INSERT INTO {b} VALUES (1,1),(2,2),(3,3)")).await;
        // a1 ← b1 ← a2 ← b2 ← a1, and b3 ↔ a3 apart.
        tab.ok(&format!("UPDATE {a} SET b = 2 WHERE id = 1")).await;
        tab.ok(&format!("UPDATE {a} SET b = 1 WHERE id = 2")).await;
        tab.ok(&format!("UPDATE {a} SET b = 3 WHERE id = 3")).await;
        let before = set.all().await;
        tab.run_backup(&format!("DELETE FROM {a} WHERE id = 1"), Choice::Auto).await.unwrap_or_else(|e| panic!("{kind:?} circle: {e}"));
        let left = set.all().await;
        assert_eq!((left[0].1.len(), left[1].1.len()), (1, 1), "{kind:?}");
        restore_is_exact(&env, &id, &set, &before, &format!("{kind:?} circle")).await;
        set.drop().await;

        // Rows of one table in a circle of their own.
        let mut set = Set::new(&tab, kind);
        let t = set.name("ring");
        set.create(&t, &format!("id INTEGER PRIMARY KEY, p INTEGER, FOREIGN KEY (p) REFERENCES {t}(id) ON DELETE CASCADE")).await;
        tab.ok(&format!("INSERT INTO {t} VALUES (1,NULL),(2,1),(3,2),(4,4),(5,NULL)")).await;
        tab.ok(&format!("UPDATE {t} SET p = 3 WHERE id = 1")).await;
        let before = set.all().await;
        tab.run_backup(&format!("DELETE FROM {t} WHERE id IN (2, 4)"), Choice::Auto).await.unwrap_or_else(|e| panic!("{kind:?} ring: {e}"));
        restore_is_exact(&env, &id, &set, &before, &format!("{kind:?} ring")).await;
        set.drop().await;
    }
}

/// A child without a key can't be followed row by row: the tables whole, or the question.
#[tokio::test]
async fn child_without_a_key() {
    for kind in KINDS {
        let env = Env::new();
        let Some(id) = open(&env, kind).await else { continue };
        let tab = env.tab(&id).await;
        let mut set = Set::new(&tab, kind);
        let (par, child) = (set.name("par"), set.name("nokey"));
        set.create(&par, "id INTEGER PRIMARY KEY, v VARCHAR(20)").await;
        set.create(&child, &format!("par INTEGER, v VARCHAR(20), FOREIGN KEY (par) REFERENCES {par}(id) ON DELETE CASCADE")).await;
        tab.ok(&format!("INSERT INTO {par} VALUES (1,'a'),(2,'b')")).await;
        tab.ok(&format!("INSERT INTO {child} VALUES (1,'x'),(1,'x'),(2,'y')")).await;
        let before = set.all().await;
        let sql = format!("DELETE FROM {par} WHERE id = 1");
        for through_grid in [false, true] {
            if through_grid {
                grid(&env, &tab, kind, &par, vec![Change::Delete { key: key("1") }], Choice::Auto).await.unwrap();
            } else {
                tab.run_backup(&sql, Choice::Auto).await.unwrap();
            }
            let e = restore_is_exact(&env, &id, &set, &before, &format!("{kind:?} no key, grid {through_grid}")).await;
            let c = e.tables.iter().find(|t| t.name == child).unwrap();
            // SQLite rows have a rowid.
            assert_eq!((c.partial, c.rows), if kind == DbKind::Sqlite { (true, 2) } else { (false, 3) }, "{kind:?}");
        }
        set.drop().await;
    }
}

/// More child rows than the limit: asked about, nothing run; "only these rows" then has them.
#[tokio::test]
async fn over_the_limit_asks() {
    for kind in KINDS {
        let env = Env::new();
        let Some(id) = open(&env, kind).await else { continue };
        let tab = env.tab(&id).await;
        env.set_limit_before(1);
        let mut set = Set::new(&tab, kind);
        let (par, child) = (set.name("par"), set.name("big"));
        set.create(&par, "id INTEGER PRIMARY KEY, v VARCHAR(20)").await;
        let text = if kind == DbKind::Mysql { "MEDIUMTEXT" } else { "TEXT" };
        set.create(&child, &format!("id INTEGER PRIMARY KEY, par INTEGER, v {text}, FOREIGN KEY (par) REFERENCES {par}(id) ON DELETE CASCADE")).await;
        tab.ok(&format!("INSERT INTO {par} VALUES (1,'a'),(2,'b')")).await;
        for i in 0..4 {
            tab.ok(&format!("INSERT INTO {child} VALUES ({i},1,'{}')", "x".repeat(400_000))).await;
        }
        let before = set.all().await;
        let sql = format!("DELETE FROM {par} WHERE id = 1");
        for through_grid in [false, true] {
            let run = |choice: Choice| {
                let (env, tab, sql, par) = (&env, &tab, &sql, &par);
                async move {
                    if through_grid {
                        grid(env, tab, kind, par, vec![Change::Delete { key: key("1") }], choice).await
                    } else {
                        tab.run_backup(sql, choice).await.map(|_| ())
                    }
                }
            };
            let n = env.list(&id).len();
            let e = run(Choice::Auto).await.expect_err("over the limit");
            assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{kind:?} grid {through_grid}: {e}");
            assert_eq!(e.data.as_ref().unwrap()["backupPlan"]["tooBig"], true);
            assert_eq!(e.data.as_ref().unwrap()["backupPlan"]["rowsAvailable"], true);
            assert_eq!(set.all().await, before, "nothing ran");
            assert_eq!(env.list(&id).len(), n, "no backup of a part");
            run(Choice::RowsOnly).await.unwrap();
            restore_is_exact(&env, &id, &set, &before, &format!("{kind:?} over the limit, grid {through_grid}")).await;
        }
        set.drop().await;
    }
}

/// Triggers on the parent (MySQL restores such a table by swapping it).
#[tokio::test]
async fn parent_with_a_trigger() {
    for kind in KINDS {
        let env = Env::new();
        let Some(id) = (if kind == DbKind::Mysql { mysql_root(&env).await } else { open(&env, kind).await }) else { continue };
        let tab = env.tab(&id).await;
        let mut set = Set::new(&tab, kind);
        let (par, child) = (set.name("par"), set.name("child"));
        set.create(&par, &format!("id INTEGER PRIMARY KEY, p INTEGER, v VARCHAR(20), FOREIGN KEY (p) REFERENCES {par}(id) ON DELETE CASCADE")).await;
        set.create(&child, &format!("id INTEGER PRIMARY KEY, par INTEGER, FOREIGN KEY (par) REFERENCES {par}(id) ON DELETE CASCADE")).await;
        tab.ok(&format!("INSERT INTO {par} VALUES (1,NULL,'root'),(2,1,'child'),(3,NULL,'other')")).await;
        tab.ok(&format!("INSERT INTO {child} VALUES (10,2),(11,3)")).await;
        match kind {
            DbKind::Postgres => {
                tab.ok(&format!("CREATE FUNCTION {par}_f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.v := 'trigger'; RETURN NEW; END $$")).await;
                tab.ok(&format!("CREATE TRIGGER {par}_t BEFORE INSERT OR UPDATE ON {par} FOR EACH ROW EXECUTE FUNCTION {par}_f()")).await;
            }
            DbKind::Mysql => tab.ok(&format!("CREATE TRIGGER {par}_t BEFORE INSERT ON {par} FOR EACH ROW SET NEW.v = 'trigger'")).await,
            _ => tab.ok(&format!("CREATE TRIGGER {par}_t AFTER INSERT ON {par} BEGIN UPDATE {par} SET v = 'trigger' WHERE id = NEW.id; END")).await,
        }
        let before = set.all().await;
        tab.run_backup(&format!("DELETE FROM {par} WHERE id = 1"), Choice::Auto).await.unwrap();
        restore_is_exact(&env, &id, &set, &before, &format!("{kind:?} trigger")).await;
        tab.ok(&format!("INSERT INTO {par} VALUES (50,NULL,'x')")).await;
        assert_eq!(tab.rows(&format!("SELECT v FROM {par} WHERE id = 50")).await, [["trigger"]], "{kind:?}: the trigger is back");
        // The foreign keys are back too.
        tab.ok(&format!("DELETE FROM {par} WHERE id = 1")).await;
        assert_eq!(tab.rows(&format!("SELECT id FROM {child}")).await, [["11"]], "{kind:?}");
        set.drop().await;
        if kind == DbKind::Postgres {
            tab.ok(&format!("DROP FUNCTION {par}_f() CASCADE")).await;
        }
    }
}

/// An agent's write is checked against its backup in its own transaction: a child row added
/// in between isn't in it.
#[tokio::test]
async fn agent_check_follows_foreign_keys() {
    for kind in KINDS {
        let env = Env::new();
        let Some(id) = open(&env, kind).await else { continue };
        let tab = env.tab(&id).await;
        let mut set = Set::new(&tab, kind);
        let (par, child) = (set.name("par"), set.name("child"));
        set.create(&par, "id INTEGER PRIMARY KEY, v VARCHAR(20)").await;
        set.create(&child, &format!("id INTEGER PRIMARY KEY, par INTEGER, FOREIGN KEY (par) REFERENCES {par}(id) ON DELETE CASCADE")).await;
        tab.ok(&format!("INSERT INTO {par} VALUES (1,'a'),(2,'b')")).await;
        tab.ok(&format!("INSERT INTO {child} VALUES (10,1),(11,2)")).await;
        let before = set.all().await;
        let cfg = env.state.store.get(&id).await.unwrap();
        let sql = format!("DELETE FROM {par} WHERE id = 1");
        let b = before_agent(&env.state, &cfg, (kind != DbKind::Sqlite).then_some("dbclient"), &sql, "n115", Choice::Auto).await.unwrap().unwrap();
        assert_eq!(b.entry.tables.iter().map(|t| t.rows).collect::<Vec<_>>(), [1, 1]);
        let rel = env.state.session_entry(&tab.sid).await.unwrap().0.relational().unwrap().clone();
        assert!(agent_covered(&env.state, &*rel, kind, &b).await.unwrap(), "{kind:?}");
        tab.ok(&format!("INSERT INTO {child} VALUES (12,1)")).await;
        assert!(!agent_covered(&env.state, &*rel, kind, &b).await.unwrap(), "{kind:?}: row 12 isn't in the backup");
        tab.ok(&format!("DELETE FROM {child} WHERE id = 12")).await;
        tab.ok(&sql).await;
        restore_is_exact(&env, &id, &set, &before, &format!("{kind:?} agent")).await;
        set.drop().await;
    }
}

/// PostgreSQL: a partitioned parent and child, and a child whose rows this account can't all
/// see.
#[tokio::test]
async fn pg_partitions_and_row_security() {
    let env = Env::new();
    let kind = DbKind::Postgres;
    let Some(id) = open(&env, kind).await else { return };
    let tab = env.tab(&id).await;
    let mut set = Set::new(&tab, kind);
    let (par, child, plain) = (set.name("pp"), set.name("pc"), set.name("pl"));
    tab.ok(&format!("CREATE TABLE {par} (id int PRIMARY KEY, v text) PARTITION BY RANGE (id)")).await;
    tab.ok(&format!("CREATE TABLE {par}_1 PARTITION OF {par} FOR VALUES FROM (0) TO (100)")).await;
    tab.ok(&format!("CREATE TABLE {par}_2 PARTITION OF {par} FOR VALUES FROM (100) TO (200)")).await;
    tab.ok(&format!("CREATE TABLE {child} (id int PRIMARY KEY, par int REFERENCES {par}(id) ON DELETE CASCADE) PARTITION BY HASH (id)")).await;
    tab.ok(&format!("CREATE TABLE {child}_1 PARTITION OF {child} FOR VALUES WITH (MODULUS 2, REMAINDER 0)")).await;
    tab.ok(&format!("CREATE TABLE {child}_2 PARTITION OF {child} FOR VALUES WITH (MODULUS 2, REMAINDER 1)")).await;
    tab.ok(&format!("CREATE TABLE {plain} (id int PRIMARY KEY, c int REFERENCES {child}(id) ON DELETE SET NULL)")).await;
    tab.ok(&format!("INSERT INTO {par} VALUES (1,'a'),(101,'b')")).await;
    tab.ok(&format!("INSERT INTO {child} SELECT g, CASE WHEN g % 3 = 0 THEN 101 ELSE 1 END FROM generate_series(1, 12) g")).await;
    tab.ok(&format!("INSERT INTO {plain} SELECT g, g FROM generate_series(1, 12) g")).await;
    let before = set.all().await;
    for through_grid in [false, true] {
        if through_grid {
            grid(&env, &tab, kind, &par, vec![Change::Delete { key: key("1") }], Choice::Auto).await.unwrap();
        } else {
            tab.run_backup(&format!("DELETE FROM {par} WHERE id = 1"), Choice::Auto).await.unwrap();
        }
        restore_is_exact(&env, &id, &set, &before, &format!("partitions, grid {through_grid}")).await;
    }
    // No foreign key acts on it: the row is in a partition, and in the backup.
    let set_v = vec![SetValue { column: "v".into(), value: EditValue::Text("z".into()) }];
    grid(&env, &tab, kind, &par, vec![Change::Update { key: key("101"), old: vec![], set: set_v }], Choice::Auto).await.unwrap();
    let e = restore_is_exact(&env, &id, &set, &before, "partition edit").await;
    assert_eq!(e.tables.iter().map(|t| t.rows).sum::<u64>(), 1);

    // Row level security hides rows of the child: said, not backed up in part.
    let role = format!("n115_r_{}", short());
    let (rp, rc) = (set.name("rp"), set.name("rc"));
    tab.ok(&format!("CREATE TABLE {rp} (id int PRIMARY KEY)")).await;
    tab.ok(&format!("CREATE TABLE {rc} (id int PRIMARY KEY, p int REFERENCES {rp}(id) ON DELETE CASCADE, who text)")).await;
    tab.ok(&format!("INSERT INTO {rp} VALUES (1)")).await;
    tab.ok(&format!("INSERT INTO {rc} VALUES (1,1,'me'),(2,1,'other')")).await;
    tab.ok(&format!("ALTER TABLE {rc} ENABLE ROW LEVEL SECURITY")).await;
    tab.ok(&format!("CREATE POLICY p ON {rc} USING (who = 'me')")).await;
    tab.ok(&format!("CREATE ROLE {role}")).await;
    tab.ok(&format!("GRANT SELECT, UPDATE, DELETE ON {rp}, {rc} TO {role}")).await;
    tab.ok(&format!("SET ROLE {role}")).await;
    let sql = format!("DELETE FROM {rp} WHERE id = 1");
    let plan = &env.plan(&tab, std::slice::from_ref(&sql)).await[0];
    assert_eq!((plan.mode, &plan.why), (Mode::Unknown, &Some(Why::CascadeHidden { table: format!("public.{rc}") })));
    assert_eq!(tab.run_backup(&sql, Choice::Auto).await.unwrap_err().code.as_deref(), Some("BACKUP_DECISION"));
    let e = grid(&env, &tab, kind, &rp, vec![Change::Delete { key: key("1") }], Choice::Auto).await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"));
    tab.ok("RESET ROLE").await;
    assert_eq!(tab.rows(&format!("SELECT count(*) FROM {rc}")).await, [["2"]]);
    set.drop().await;
    tab.ok(&format!("DROP ROLE {role}")).await;
}

/// MySQL: the WHERE means the session's time zone; the backup has the rows it changes.
#[tokio::test]
async fn mysql_time_zone_of_the_where() {
    let env = Env::new();
    let kind = DbKind::Mysql;
    let Some(id) = open(&env, kind).await else { return };
    let tab = env.tab(&id).await;
    let mut set = Set::new(&tab, kind);
    let t = set.name("tz");
    set.create(&t, "id INTEGER PRIMARY KEY, at TIMESTAMP NULL").await;
    tab.ok("SET time_zone = '+08:00'").await;
    tab.ok(&format!("INSERT INTO {t} VALUES (1,'2026-01-01 04:00:00'),(2,'2026-01-01 12:00:00')")).await;
    let before = set.all().await;
    tab.run_backup(&format!("DELETE FROM {t} WHERE at < '2026-01-01 08:00:00'"), Choice::Auto).await.unwrap();
    assert_eq!(env.last(&id).tables[0].rows, 1, "row 1, not both or none");
    restore_is_exact(&env, &id, &set, &before, "time zone").await;
    set.drop().await;
}

struct Answer(db_client_lib::transfer::job::Decision);

impl db_client_lib::transfer::job::Sink for Answer {
    fn progress(&self, _: &db_client_lib::transfer::job::Progress) {}
    fn ask(&self, _: db_client_lib::transfer::job::Question, answer: tokio::sync::oneshot::Sender<db_client_lib::transfer::job::Decision>) {
        let _ = answer.send(self.0);
    }
}

/// "Run SQL File" on a table over the limit, rows of each statement: one entry with the child
/// rows in it, and a key changed twice is followed (the last statement changes the row
/// otherwise, so it stays until new rows are to go).
#[tokio::test]
async fn sql_file_rows_of_each_statement() {
    use db_client_lib::transfer::job::{Decision, Job};
    for kind in KINDS {
        let env = Env::new();
        let Some(id) = open(&env, kind).await else { continue };
        let tab = env.tab(&id).await;
        env.set_limit_before(1);
        let mut set = Set::new(&tab, kind);
        let (par, child) = (set.name("par"), set.name("child"));
        let text = if kind == DbKind::Mysql { "MEDIUMTEXT" } else { "TEXT" };
        set.create(&par, &format!("id INTEGER PRIMARY KEY, v {text}")).await;
        set.create(&child, &format!("id INTEGER PRIMARY KEY, par INTEGER, FOREIGN KEY (par) REFERENCES {par}(id) ON DELETE CASCADE ON UPDATE CASCADE")).await;
        for i in 1..=6 {
            tab.ok(&format!("INSERT INTO {par} VALUES ({i},'{}')", "x".repeat(400_000))).await;
            tab.ok(&format!("INSERT INTO {child} VALUES ({i}0,{i})")).await;
        }
        if kind != DbKind::Sqlite {
            tab.ok(&format!("ANALYZE {}{par}", if kind == DbKind::Mysql { "TABLE " } else { "" })).await;
        }
        if kind == DbKind::Postgres {
            tab.ok(&format!("ALTER TABLE {par} ALTER v SET STORAGE EXTERNAL")).await;
            tab.ok(&format!("UPDATE {par} SET v = v || ''")).await;
        }
        let before = set.all().await;
        let file = env.dir.join("n115.sql");
        std::fs::write(&file, format!("DELETE FROM {par} WHERE id = 1;\nUPDATE {par} SET id = 50 WHERE id = 5;\nUPDATE {par} SET id = id * 10 WHERE id = 50;\nUPDATE {par} SET v = 'y' WHERE id = 500;\n")).unwrap();
        let cfg = env.state.store.get(&id).await.unwrap();
        let db = (kind != DbKind::Sqlite).then(|| "dbclient".to_owned());
        let conn = env.state.open_dedicated(&id, db.as_deref()).await.unwrap();
        let rel = conn.relational().unwrap().clone();
        let job = Job::new("n115", std::sync::Arc::new(Answer(Decision::RowsOnly)));
        let hook = db_client_lib::commands::backup::FileHook::new(&env.state, env.state.saved(&cfg.id).await.unwrap(), rel.clone(), db, Choice::Auto, "n115.sql".into(), Some(job.clone()), true, false);
        let req = serde_json::from_value(serde_json::json!({ "path": file.to_string_lossy() })).unwrap();
        db_client_lib::transfer::sqlfile::run_hooked(rel, kind, &req, &job, Some(&hook)).await.unwrap();
        let _ = conn.base().close().await;
        assert_eq!(env.list(&id).len(), 1, "{kind:?}: one entry");
        let e = restore_keeps_moved_rows(&env, &id, &set, &before, &format!("{kind:?} file"), 1).await;
        assert_eq!(e.tables.iter().map(|t| (t.rows, t.partial)).collect::<Vec<_>>(), [(2, true), (2, true)], "{kind:?}");
        set.drop().await;
    }
}

/// A connection that can't read the child table: the change stops, nothing is backed up in
/// part.
#[tokio::test]
async fn pg_child_not_readable() {
    let env = Env::new();
    let kind = DbKind::Postgres;
    let Some(id) = open(&env, kind).await else { return };
    let tab = env.tab(&id).await;
    let mut set = Set::new(&tab, kind);
    let (par, child) = (set.name("par"), set.name("child"));
    let role = format!("n115_r_{}", short());
    set.create(&par, "id INTEGER PRIMARY KEY").await;
    set.create(&child, &format!("id INTEGER PRIMARY KEY, par INTEGER REFERENCES {par}(id) ON DELETE CASCADE")).await;
    tab.ok(&format!("INSERT INTO {par} VALUES (1)")).await;
    tab.ok(&format!("INSERT INTO {child} VALUES (1, 1)")).await;
    let before = set.all().await;
    tab.ok(&format!("CREATE ROLE {role}")).await;
    tab.ok(&format!("GRANT SELECT, UPDATE, DELETE ON {par} TO {role}")).await;
    tab.ok(&format!("SET ROLE {role}")).await;
    let n = env.list(&id).len();
    let e = tab.run_backup(&format!("DELETE FROM {par} WHERE id = 1"), Choice::Auto).await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("BACKUP_FAILED"), "{e}");
    let e = grid(&env, &tab, kind, &par, vec![Change::Delete { key: key("1") }], Choice::Auto).await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("BACKUP_FAILED"), "{e}");
    tab.ok("RESET ROLE").await;
    assert_eq!(set.all().await, before);
    assert_eq!(env.list(&id).len(), n);
    set.drop().await;
    tab.ok(&format!("DROP ROLE {role}")).await;
}
