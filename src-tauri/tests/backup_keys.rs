//! A restore puts a changed key back only when the change set
//! nothing else and every other column still says it is the same row. Otherwise the row under the
//! new key may be someone else's: it stays, next to the backup's (whatever is asked, as
//! the backup has only some of the rows).
#![allow(clippy::all, clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::disallowed_methods)]

mod backup_common;
use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::restore::{rows_to_delete, Preview};
use db_client_lib::commands::backup::backup_restore_in;
use db_client_lib::commands::edit::save_with;
use db_client_lib::drivers::{DbKind, TableRef};
use db_client_lib::edit::{CellValue, Change, EditValue, SetValue};
use db_client_lib::value::Cell;

const KINDS: [DbKind; 3] = [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql];

async fn open(env: &Env, kind: DbKind) -> Option<String> {
    let cfg = match kind {
        DbKind::Sqlite => return Some(env.sqlite_conn().await),
        DbKind::Postgres => pg_from_env(),
        _ => mysql_from_env(),
    };
    let Some((c, p)) = cfg else {
        println!("SKIPPED backup_keys: {kind:?} not set");
        return None;
    };
    Some(env.add(c, p).await)
}

/// Tables of one case, children first, dropped before and after.
struct T<'a> {
    tab: Tab<'a>,
    names: Vec<String>,
}

impl T<'_> {
    async fn all(&self) -> Vec<Vec<Vec<String>>> {
        let mut out = vec![];
        for n in &self.names {
            let mut r = self.tab.rows(&format!("SELECT * FROM {n}")).await;
            r.sort();
            out.push(r);
        }
        out
    }
    async fn drop(&self) {
        for n in &self.names {
            self.tab.ok(&format!("DROP TABLE IF EXISTS {n}")).await;
        }
    }
}

async fn change(env: &Env, t: &T<'_>, kind: DbKind, grid: bool, table: &str, from: &str, set: &[(&str, &str)]) {
    if grid {
        let set = set.iter().map(|(c, v)| SetValue { column: (*c).into(), value: EditValue::Text((*v).into()) }).collect();
        let ch = Change::Update { key: vec![CellValue { column: "k".into(), value: Cell::Text(from.into()) }], old: vec![], set };
        let tr = TableRef {
            database: match kind {
                DbKind::Sqlite => "main".into(),
                DbKind::Mysql => mysql_from_env().unwrap().0.database.unwrap(),
                _ => pg_from_env().unwrap().0.database.unwrap(),
            },
            schema: (kind == DbKind::Postgres).then(|| "public".into()),
            name: table.into(),
        };
        save_with(&env.state, &t.tab.sid, &tr, &[ch], false, None, Choice::Auto).await.unwrap();
    } else {
        let set: Vec<String> = set.iter().map(|(c, v)| format!("{c} = '{v}'")).collect();
        t.tab.run_backup(&format!("UPDATE {table} SET {} WHERE k = '{from}'", set.join(", ")), Choice::Auto).await.unwrap();
    }
}

/// Restores with new rows kept, undoes it, restores with them gone, undoes that. Returns the
/// first preview and the rows after each restore.
#[allow(clippy::type_complexity)]
async fn both_ways(env: &Env, id: &str, t: &T<'_>, what: &str) -> (Preview, Vec<Vec<Vec<String>>>, Preview, Vec<Vec<Vec<String>>>) {
    let now = t.all().await;
    let e = env.last(id);
    let mut req = env.request(id, &e);
    let keep = env.preview(&req).await;
    let o = backup_restore_in(&env.state, &req).await.unwrap_or_else(|e| panic!("{what}: {e}"));
    let kept = t.all().await;
    env.undo(id, o.before_id.as_deref().unwrap()).await;
    assert_eq!(t.all().await, now, "{what}: undone, new rows kept");
    req.delete_new_rows = true;
    let gone = env.preview(&req).await;
    req.confirm_rows = Some(rows_to_delete(&gone));
    let o = backup_restore_in(&env.state, &req).await.unwrap_or_else(|e| panic!("{what}, new rows gone: {e}"));
    let exact = t.all().await;
    env.undo(id, o.before_id.as_deref().unwrap()).await;
    assert_eq!(t.all().await, now, "{what}: undone, new rows gone");
    (keep, kept, gone, exact)
}

fn r(rows: &[&[&str]]) -> Vec<Vec<String>> {
    rows.iter().map(|r| r.iter().map(|s| (*s).to_owned()).collect()).collect()
}

/// One change sets the key and the only other column; the new key is
/// someone else's later row, also one that happens to look like the backup's. SQL and grid, with
/// and without a foreign key.
#[tokio::test]
async fn key_and_value_changed_then_taken() {
    for kind in KINDS {
        for (fk, grid, theirs) in [(false, false, "999"), (false, true, "999"), (true, false, "999"), (true, true, "999"), (false, false, "3"), (false, true, "3"), (true, false, "3"), (true, true, "3")] {
            let env = Env::new();
            let Some(id) = open(&env, kind).await else { continue };
            let what = format!("{kind:?} fk={fk} grid={grid} theirs={theirs}");
            let s = short();
            let (p, c) = (format!("n115_p_{s}"), format!("n115_c_{s}"));
            let t = T { tab: env.tab(&id).await, names: if fk { vec![c.clone(), p.clone()] } else { vec![p.clone()] } };
            t.tab.ok(&format!("CREATE TABLE {p}(k varchar(9) PRIMARY KEY, v int)")).await;
            t.tab.ok(&format!("INSERT INTO {p} VALUES('a',1),('c',3)")).await;
            if fk {
                t.tab.ok(&format!("CREATE TABLE {c}(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES {p}(k) ON UPDATE CASCADE ON DELETE SET NULL)")).await;
                t.tab.ok(&format!("INSERT INTO {c} VALUES(10,'c')")).await;
            }
            let before = t.all().await;
            change(&env, &t, kind, grid, &p, "c", &[("k", "z"), ("v", "30")]).await;
            t.tab.ok(&format!("DELETE FROM {p} WHERE k='z'")).await;
            t.tab.ok(&format!("INSERT INTO {p} VALUES('z',{theirs})")).await;
            let (keep, kept, _, exact) = both_ways(&env, &id, &t, &what).await;
            let x = keep.tables.iter().find(|x| x.name == p).unwrap();
            assert_eq!(x.missing_rows, Some(1), "{what}");
            // PostgreSQL and MySQL don't note changed keys here (docs/backup.md 19.5): the row
            // stays whatever is chosen.
            let noted = fk || grid || kind == DbKind::Sqlite;
            assert_eq!((x.keys_back.unwrap_or(0), x.keys_kept), (0, noted.then_some(1)), "{what}");
            assert_eq!(kept.last().unwrap(), &r(&[&["a", "1"], &["c", "3"], &["z", theirs]]), "{what}");
            if fk {
                assert_eq!(kept[0], before[0], "{what}: the child points at the old key again");
            }
            assert_eq!(exact, kept, "{what}: the backup has some rows only, none is deleted");
            t.drop().await;
        }
    }
}

/// Only the key changed and nothing else in the row: it goes back, children with it (also when
/// the reference is in their own key, which by itself would say nothing about the row).
#[tokio::test]
async fn only_the_key_changed() {
    for kind in KINDS {
        for grid in [false, true] {
            let env = Env::new();
            let Some(id) = open(&env, kind).await else { continue };
            let what = format!("{kind:?} grid={grid}");
            let s = short();
            let (p, c, g) = (format!("n115_p_{s}"), format!("n115_c_{s}"), format!("n115_g_{s}"));
            let t = T { tab: env.tab(&id).await, names: vec![g.clone(), c.clone(), p.clone()] };
            t.tab.ok(&format!("CREATE TABLE {p}(k varchar(9) PRIMARY KEY, v int)")).await;
            t.tab.ok(&format!("CREATE TABLE {c}(k varchar(9), n int, PRIMARY KEY(k, n), FOREIGN KEY(k) REFERENCES {p}(k) ON UPDATE CASCADE ON DELETE CASCADE)")).await;
            t.tab.ok(&format!("CREATE TABLE {g}(k varchar(9), n int, m int, PRIMARY KEY(k, n, m), FOREIGN KEY(k, n) REFERENCES {c}(k, n) ON UPDATE CASCADE ON DELETE CASCADE)")).await;
            t.tab.ok(&format!("INSERT INTO {p} VALUES('a',1),('c',3)")).await;
            t.tab.ok(&format!("INSERT INTO {c} VALUES('a',1),('c',1),('c',2)")).await;
            t.tab.ok(&format!("INSERT INTO {g} VALUES('a',1,1),('c',1,1),('c',2,5)")).await;
            let before = t.all().await;
            change(&env, &t, kind, grid, &p, "c", &[("k", "z")]).await;
            let (keep, kept, gone, exact) = both_ways(&env, &id, &t, &what).await;
            assert_eq!((kept, exact), (before.clone(), before), "{what}");
            let said: Vec<_> = keep.tables.iter().map(|x| (x.keys_back, x.keys_kept, x.missing_rows)).collect();
            assert_eq!(said, [(Some(1), Some(0), Some(0)), (Some(2), Some(0), Some(0)), (Some(2), Some(0), Some(0))], "{what}");
            assert_eq!(rows_to_delete(&gone), 0, "{what}");
            t.drop().await;
        }
    }
}

/// The key and a value changed, another column is UNIQUE, and the references are in the
/// children's keys (one with a column of its own). The old row can't come back next to the new
/// one: nothing changes, and the message names the two ways out (a new table, or the row that is
/// in the way); asking for new rows to go is no third one and deletes nothing.
#[tokio::test]
async fn unique_column_and_keys_of_children() {
    for kind in KINDS {
        for (grid, unique) in [(false, false), (true, false), (false, true), (true, true)] {
            let env = Env::new();
            let Some(id) = open(&env, kind).await else { continue };
            let what = format!("{kind:?} grid={grid} unique={unique}");
            let s = short();
            let (p, c, w) = (format!("n115_p_{s}"), format!("n115_c_{s}"), format!("n115_w_{s}"));
            let t = T { tab: env.tab(&id).await, names: vec![w.clone(), c.clone(), p.clone()] };
            t.tab.ok(&format!("CREATE TABLE {p}(k varchar(9) PRIMARY KEY, v int, u varchar(9){})", if unique { " UNIQUE" } else { "" })).await;
            t.tab.ok(&format!("CREATE TABLE {c}(k varchar(9), n int, PRIMARY KEY(k, n), FOREIGN KEY(k) REFERENCES {p}(k) ON UPDATE CASCADE ON DELETE CASCADE)")).await;
            t.tab.ok(&format!("CREATE TABLE {w}(k varchar(9), n int, x int, PRIMARY KEY(k, n), FOREIGN KEY(k) REFERENCES {p}(k) ON UPDATE CASCADE ON DELETE CASCADE)")).await;
            t.tab.ok(&format!("INSERT INTO {p} VALUES('a',1,'A'),('c',3,'C')")).await;
            for x in [&c, &w] {
                let tail = if x == &w { ",7" } else { "" };
                t.tab.ok(&format!("INSERT INTO {x} VALUES('a',1{tail}),('c',1{tail}),('c',2{tail})")).await;
            }
            let before = t.all().await;
            change(&env, &t, kind, grid, &p, "c", &[("k", "z"), ("v", "30")]).await;
            t.tab.ok(&format!("INSERT INTO {c} VALUES('z',99)")).await;
            let now = t.all().await;
            let e = env.last(&id);
            let mut req = env.request(&id, &e);
            let pv = env.preview(&req).await;
            let said = |p: &Preview, n: &str| p.tables.iter().find(|x| x.name == n).map(|x| (x.keys_back, x.keys_kept)).unwrap();
            assert_eq!((said(&pv, &p), said(&pv, &c)), ((Some(0), Some(1)), (Some(0), Some(2))), "{what}");
            let kept = backup_restore_in(&env.state, &req).await;
            if unique {
                let e = kept.unwrap_err();
                assert_eq!(e.code.as_deref(), Some("BACKUP_KEPT_IN_THE_WAY"), "{what}: {e}");
                assert!(e.message.contains(&p), "{what}: {e}");
                assert_eq!(t.all().await, now, "{what}: nothing changed");
            } else {
                let o = kept.unwrap_or_else(|e| panic!("{what}: {e}"));
                let after = t.all().await;
                for (x, y) in before.iter().zip(&after) {
                    assert!(x.iter().all(|r| y.contains(r)), "{what}: {after:?}");
                }
                assert_eq!(after[2], r(&[&["a", "1", "A"], &["c", "3", "C"], &["z", "30", "C"]]), "{what}");
                assert_eq!(after[1].len(), before[1].len() + 3, "{what}: two from the change and theirs");
                // The same key and value under a parent that stayed: goes back on its own once
                // the old parent is there.
                assert_eq!(after[0], before[0], "{what}");
                env.undo(&id, o.before_id.as_deref().unwrap()).await;
                assert_eq!(t.all().await, now, "{what}: undone");
            }
            req.delete_new_rows = true;
            let pv = env.preview(&req).await;
            assert_eq!((rows_to_delete(&pv), pv.tables.iter().all(|x| x.cascade.is_empty())), (0, true), "{what}");
            let gone = backup_restore_in(&env.state, &req).await;
            if unique {
                let e = gone.unwrap_err();
                assert_eq!(e.code.as_deref(), Some("BACKUP_KEPT_IN_THE_WAY"), "{what}: {e}");
                assert!(e.message.contains("恢复成新表") && !e.message.contains("选“删掉”"), "{what}: {e}");
                // Second way out: the row in the way is dealt with first.
                t.tab.ok(&format!("UPDATE {p} SET u = 'Z' WHERE k = 'z'")).await;
                env.restore(&req).await;
                assert!(t.all().await[2].contains(&vec!["c".into(), "3".into(), "C".into()]), "{what}");
            } else {
                env.undo(&id, gone.unwrap().before_id.as_deref().unwrap()).await;
                assert_eq!(t.all().await, now, "{what}: undone");
            }
            t.drop().await;
        }
    }
}

/// The children may not lose their parent (no ON DELETE action), and on MySQL the parent has a
/// trigger, so it is swapped: key alone, and key with a value.
#[tokio::test]
async fn children_that_hold_on_and_a_swapped_parent() {
    for kind in KINDS {
        for trigger in [false, true] {
            if trigger && kind != DbKind::Mysql {
                continue;
            }
            for value in [false, true] {
                let env = Env::new();
                // Only root may create triggers with binary logging on.
                let id = match kind {
                    DbKind::Mysql => {
                        let Some((mut c, _)) = mysql_from_env() else { continue };
                        let Some(root) = std::env::var("TEST_MYSQL_ROOT_URL").ok().filter(|u| !u.is_empty()) else { continue };
                        c.user = Some("root".into());
                        let pw = root.split(':').nth(2).and_then(|x| x.split('@').next()).map(str::to_owned);
                        env.add(c, pw).await
                    }
                    _ => match open(&env, kind).await {
                        Some(id) => id,
                        None => continue,
                    },
                };
                let what = format!("{kind:?} trigger={trigger} value={value}");
                let s = short();
                let (p, c, w, n) = (format!("n115_p_{s}"), format!("n115_c_{s}"), format!("n115_w_{s}"), format!("n115_n_{s}"));
                let t = T { tab: env.tab(&id).await, names: vec![n.clone(), w.clone(), c.clone(), p.clone()] };
                t.tab.ok(&format!("CREATE TABLE {p}(k varchar(9) PRIMARY KEY, v int)")).await;
                t.tab.ok(&format!("CREATE TABLE {c}(k varchar(9), n int, PRIMARY KEY(k, n), FOREIGN KEY(k) REFERENCES {p}(k) ON UPDATE CASCADE)")).await;
                t.tab.ok(&format!("CREATE TABLE {w}(k varchar(9), n int, x int, PRIMARY KEY(k, n), FOREIGN KEY(k) REFERENCES {p}(k) ON UPDATE CASCADE)")).await;
                t.tab.ok(&format!("CREATE TABLE {n}(id int PRIMARY KEY, k varchar(9) NOT NULL, FOREIGN KEY(k) REFERENCES {p}(k) ON UPDATE CASCADE)")).await;
                t.tab.ok(&format!("INSERT INTO {p} VALUES('a',1),('c',3)")).await;
                t.tab.ok(&format!("INSERT INTO {c} VALUES('a',1),('c',1),('c',2)")).await;
                t.tab.ok(&format!("INSERT INTO {w} VALUES('a',1,7),('c',1,8)")).await;
                t.tab.ok(&format!("INSERT INTO {n} VALUES(1,'a'),(2,'c')")).await;
                if trigger {
                    t.tab.ok(&format!("CREATE TRIGGER {p}_t BEFORE UPDATE ON {p} FOR EACH ROW SET @n115 = 1")).await;
                }
                let before = t.all().await;
                let set: &[(&str, &str)] = if value { &[("k", "z"), ("v", "30")] } else { &[("k", "z")] };
                change(&env, &t, kind, false, &p, "c", set).await;
                let (_, kept, _, exact) = both_ways(&env, &id, &t, &what).await;
                for (x, y) in before.iter().zip(&kept) {
                    assert!(x.iter().all(|r| y.contains(r)), "{what}: {kept:?}");
                }
                assert_eq!(kept[0], before[0], "{what}: no row left at the new key");
                assert_eq!(exact, kept, "{what}: none is deleted");
                t.drop().await;
            }
        }
    }
}
