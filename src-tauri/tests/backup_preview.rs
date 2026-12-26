//! 1.15.1: the restore preview says what the restore does. Databases of its own, see
//! `backup_common::own_db`.

mod backup_common;

use backup_common::own_db;
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::restore::Request;
use db_client_lib::drivers::DbKind;

/// A key that ignores letter case: a row added since under the other spelling is the same key
/// for the database, so it is written over, and the preview counts it as changed.
#[tokio::test]
async fn a_key_in_another_case_is_written_over() {
    for (kind, create, two) in [
        (DbKind::Sqlite, "CREATE TABLE n1151b_k(k TEXT COLLATE NOCASE PRIMARY KEY, v INTEGER)", false),
        (DbKind::Sqlite, "CREATE TABLE n1151b_k(k TEXT COLLATE NOCASE, n INTEGER, v INTEGER, PRIMARY KEY(k, n))", true),
        (DbKind::Mysql, "CREATE TABLE n1151b_k(k VARCHAR(9) PRIMARY KEY, v INTEGER)", false),
        (DbKind::Mysql, "CREATE TABLE n1151b_k(k VARCHAR(9), n INTEGER, v INTEGER, PRIMARY KEY(k, n))", true),
        // Another case is another key here.
        (DbKind::Postgres, "CREATE TABLE n1151b_k(k VARCHAR(9) PRIMARY KEY, v INTEGER)", false),
        (DbKind::Sqlite, "CREATE TABLE n1151b_k(k TEXT PRIMARY KEY, v INTEGER)", false),
    ] {
        for (whole, delete_new) in [(false, false), (true, false), (true, true)] {
            own_db(kind, "a_key_in_another_case_is_written_over", async |env, id, _| {
                let same = create.contains("NOCASE") || kind == DbKind::Mysql;
                let row = |k: &str, v: i32| if two { format!("('{k}',1,{v})") } else { format!("('{k}',{v})") };
                let t = env.tab(id).await;
                t.ok(create).await;
                t.ok(&format!("INSERT INTO n1151b_k VALUES {},{},{}", row("a", 1), row("b", 2), row("c", 3))).await;
                // Before a change of every row, or of one.
                t.run_backup(if whole { "DELETE FROM n1151b_k" } else { "DELETE FROM n1151b_k WHERE k = 'c'" }, Choice::Auto).await.unwrap();
                if whole {
                    t.ok(&format!("INSERT INTO n1151b_k VALUES {},{}", row("a", 1), row("b", 9))).await;
                }
                t.ok(&format!("INSERT INTO n1151b_k VALUES {},{}", row("C", 30), row("z", 26))).await;
                let req = Request { delete_new_rows: delete_new, ..env.request(id, &env.last(id)) };
                let p = env.preview(&req).await.tables.remove(0);
                let what = format!("{create} whole={whole} delete={delete_new}: {:?} {:?} {:?}", p.changed_rows, p.missing_rows, p.new_rows);
                let changed = u64::from(whole) + u64::from(same);
                assert_eq!((p.changed_rows, p.missing_rows), (Some(changed), Some(u64::from(!same))), "{what}");
                assert_eq!(p.new_rows, whole.then_some(if same { 1 } else { 2 }), "{what}");
                // And that is what happens.
                let out = env.restore(&req).await;
                let d = &out.tables[0];
                assert_eq!((d.updated, d.inserted), (changed, u64::from(!same)), "{what}: {d:?}");
                assert_eq!(d.deleted, if delete_new { p.new_rows.unwrap() } else { 0 }, "{what}: {d:?}");
                assert_eq!(t.rows("SELECT v FROM n1151b_k WHERE k = 'c'").await, [["3"]], "{what}");
            })
            .await;
        }
    }
}

/// Deleting the new rows hits a foreign key that doesn't let them go: the preview says so, when
/// that is the only foreign key there is, and when it is further down.
#[tokio::test]
async fn a_key_that_blocks_is_said_first() {
    for kind in [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql] {
        for rule in ["", " ON DELETE RESTRICT"] {
            own_db(kind, "a_key_that_blocks_is_said_first", async |env, id, _| {
                let t = env.tab(id).await;
                t.ok("CREATE TABLE n1151b_p(id INTEGER PRIMARY KEY, v INTEGER)").await;
                t.ok("INSERT INTO n1151b_p VALUES (1,1)").await;
                t.run_backup("UPDATE n1151b_p SET v = 2", Choice::Auto).await.unwrap();
                let req = Request { delete_new_rows: true, ..env.request(id, &env.last(id)) };
                t.ok(&format!("CREATE TABLE n1151b_c(id INTEGER PRIMARY KEY, p INTEGER, FOREIGN KEY (p) REFERENCES n1151b_p(id){rule})")).await;
                t.ok("INSERT INTO n1151b_p VALUES (2,1)").await;
                t.ok("INSERT INTO n1151b_c VALUES (1,1)").await;
                let said = async || {
                    let p = env.preview(&req).await.tables.remove(0);
                    p.cascade.iter().map(|c| (c.table.rsplit('.').next().unwrap().to_owned(), c.rows, c.action.clone())).collect::<Vec<_>>()
                };
                // It points at a row that stays.
                assert_eq!(said().await, [], "{kind:?}{rule}");
                t.ok("INSERT INTO n1151b_c VALUES (2,2),(3,2)").await;
                assert_eq!(said().await, [("n1151b_c".to_owned(), Some(2), "restrict".to_owned())], "{kind:?}{rule}");
                // The second level.
                t.ok("DROP TABLE n1151b_c").await;
                t.ok("CREATE TABLE n1151b_c(id INTEGER PRIMARY KEY, p INTEGER, FOREIGN KEY (p) REFERENCES n1151b_p(id) ON DELETE CASCADE)").await;
                t.ok(&format!("CREATE TABLE n1151b_g(c INTEGER, FOREIGN KEY (c) REFERENCES n1151b_c(id){rule})")).await;
                t.ok("INSERT INTO n1151b_c VALUES (1,1),(2,2)").await;
                t.ok("INSERT INTO n1151b_g VALUES (1),(2)").await;
                assert_eq!(said().await, [("n1151b_c".to_owned(), Some(1), "cascade".to_owned()), ("n1151b_g".to_owned(), None, "restrict".to_owned())], "{kind:?}{rule}");
                let go = Request { confirm_rows: Some(1), confirm_uncounted: true, ..req.clone() };
                let e = db_client_lib::commands::backup::backup_restore_in(&env.state, &go).await.unwrap_err();
                assert_ne!(e.code.as_deref(), Some("BACKUP_CONFIRM_ROWS"), "{kind:?}{rule}: {e:?}");
                assert_eq!(t.rows("SELECT count(*) FROM n1151b_p").await, [["2"]]);
                // Nothing to delete: nothing to say.
                t.ok("DELETE FROM n1151b_g WHERE c = 2").await;
                t.ok("DELETE FROM n1151b_p WHERE id = 2").await;
                assert_eq!(said().await, [], "{kind:?}{rule}");
            })
            .await;
        }
    }
}

/// A linked table this account can't lock or read: the preview refuses with the restore's own
/// words, and keeping the new rows still works; with just enough rights it goes through.
#[tokio::test]
async fn missing_rights_are_said_first() {
    use db_client_lib::store::config::ConnectionConfig;
    for kind in [DbKind::Postgres, DbKind::Mysql] {
        own_db(kind, "missing_rights_are_said_first", async |env, id, db| {
            let pg = kind == DbKind::Postgres;
            let all = env.tab(id).await;
            all.ok("CREATE TABLE n1151b_p(id INTEGER PRIMARY KEY, v INTEGER)").await;
            all.ok("CREATE TABLE n1151b_c(id INTEGER PRIMARY KEY, p INTEGER, FOREIGN KEY (p) REFERENCES n1151b_p(id) ON DELETE CASCADE)").await;
            all.ok("INSERT INTO n1151b_p VALUES (1,1)").await;
            let user = format!("{db}_app");
            let (cfg, who) = if pg {
                all.ok(&format!("CREATE ROLE {user} LOGIN PASSWORD 'n1151b'")).await;
                all.ok(&format!("GRANT {user} TO current_user")).await;
                all.ok(&format!("ALTER TABLE n1151b_p OWNER TO {user}")).await;
                (backup_common::pg_from_env().unwrap().0, user.clone())
            } else {
                all.ok(&format!("CREATE USER '{user}'@'%' IDENTIFIED BY 'n1151b'")).await;
                all.ok(&format!("GRANT ALL ON {db}.n1151b_p TO '{user}'@'%'")).await;
                // (As an account that can see its foreign keys' tables.)
                all.ok(&format!("GRANT REFERENCES ON {db}.n1151b_c TO '{user}'@'%'")).await;
                (backup_common::mysql_from_env().unwrap().0, format!("'{user}'@'%'"))
            };
            let app = env.add(ConnectionConfig { id: String::new(), database: Some(db.into()), user: Some(user.clone()), ..cfg }, Some("n1151b".into())).await;
            let t = env.tab(&app).await;
            t.run_backup("UPDATE n1151b_p SET v = 2", Choice::Auto).await.unwrap();
            let e = env.last(&app);
            all.ok("INSERT INTO n1151b_p VALUES (2,1)").await;
            all.ok("INSERT INTO n1151b_c VALUES (1,1),(2,2)").await;
            let del = Request { delete_new_rows: true, ..env.request(&app, &e) };
            for (grant, enough) in [(None, false), (Some("SELECT"), false), (Some("SELECT, UPDATE"), true)] {
                if let Some(g) = grant {
                    all.ok(&format!("GRANT {g} ON {} TO {who}", if pg { "n1151b_c".to_owned() } else { format!("{db}.n1151b_c") })).await;
                }
                let what = format!("{kind:?} {grant:?}");
                let p = env.preview(&del).await;
                assert_eq!(p.refused.is_none(), enough, "{what}: {:?}", p.refused);
                assert_eq!(env.preview(&env.request(&app, &e)).await.refused, None, "{what}: kept");
                // (MySQL's restore needs rights on the whole database for its own tables; the lock it
                // would take is the one the preview asks for.)
                if !pg {
                    assert!(enough || p.refused.unwrap().contains("command denied"), "{what}");
                    continue;
                }
                let go = Request { confirm_rows: Some(1), confirm_uncounted: true, ..del.clone() };
                let r = db_client_lib::commands::backup::backup_restore_in(&env.state, &go).await;
                assert_eq!(r.as_ref().err().map(|x| &x.message), p.refused.as_ref(), "{what}");
                if !enough {
                    assert!(p.refused.unwrap().contains("n1151b_c"), "{what}");
                    assert_eq!(all.rows("SELECT count(*) FROM n1151b_c").await, [["2"]], "{what}");
                }
            }
            if pg {
                assert_eq!(all.rows("SELECT id, v FROM n1151b_p").await, [["1", "1"]]);
                assert_eq!(all.rows("SELECT id FROM n1151b_c").await, [["1"]]);
                all.ok(&format!("REASSIGN OWNED BY {user} TO current_user")).await;
                all.ok(&format!("DROP OWNED BY {user}")).await;
            } else {
                all.ok(&format!("DROP USER {who}")).await;
            }
        })
        .await;
    }
}

/// A child table's triggers run for the rows that go or change with the parent's, and what they
/// write isn't backed up: said. Not on MySQL (it runs none then), nor for INSERT triggers.
#[tokio::test]
async fn triggers_of_linked_tables_are_said() {
    for kind in [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql] {
        own_db(kind, "triggers_of_linked_tables_are_said", async |env, id, _| {
            let t = env.tab(id).await;
            for s in [
                "CREATE TABLE n1151b_p(id INTEGER PRIMARY KEY, u INTEGER UNIQUE, v INTEGER)",
                "CREATE TABLE n1151b_c(id INTEGER PRIMARY KEY, p INTEGER, FOREIGN KEY (p) REFERENCES n1151b_p(id) ON DELETE CASCADE)",
                "CREATE TABLE n1151b_f(id INTEGER PRIMARY KEY, u INTEGER, FOREIGN KEY (u) REFERENCES n1151b_p(u) ON UPDATE CASCADE)",
                "CREATE TABLE n1151b_log(n INTEGER)",
                "INSERT INTO n1151b_p VALUES (1,1,1)",
                "INSERT INTO n1151b_log VALUES (0)",
            ] {
                t.ok(s).await;
            }
            if kind == DbKind::Postgres {
                t.ok("CREATE FUNCTION n1151b_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN UPDATE n1151b_log SET n = n + 1; RETURN NULL; END $$").await;
            }
            for (name, on, event) in [("a", "n1151b_c", "DELETE"), ("b", "n1151b_f", "UPDATE"), ("own", "n1151b_p", "DELETE")] {
                let body = if kind == DbKind::Postgres { "EXECUTE FUNCTION n1151b_fn()" } else if kind == DbKind::Mysql { "UPDATE n1151b_log SET n = n + 1" } else { "BEGIN UPDATE n1151b_log SET n = n + 1; END" };
                t.ok(&format!("CREATE TRIGGER n1151b_{name} AFTER {event} ON {on} FOR EACH ROW {body}")).await;
            }
            t.run_backup("UPDATE n1151b_p SET v = 2", Choice::Auto).await.unwrap();
            t.ok("INSERT INTO n1151b_p VALUES (2,2,2)").await;
            t.ok("INSERT INTO n1151b_c VALUES (2,2)").await;
            let said = async |delete_new_rows: bool| {
                let req = Request { delete_new_rows, ..env.request(id, &env.last(id)) };
                let p = env.preview(&req).await.tables.remove(0);
                p.linked_triggers.iter().map(|s| s.rsplit('.').next().unwrap().to_owned()).collect::<Vec<_>>()
            };
            let mysql = kind == DbKind::Mysql;
            assert_eq!(said(true).await, if mysql { vec![] } else { vec!["n1151b_c", "n1151b_f"] }, "{kind:?}");
            assert_eq!(said(false).await, if mysql { vec![] } else { vec!["n1151b_f"] }, "{kind:?}");
            t.ok(&format!("DROP TRIGGER n1151b_b{}", if kind == DbKind::Postgres { " ON n1151b_f" } else { "" })).await;
            assert_eq!(said(false).await, Vec::<String>::new(), "{kind:?}");
            if !mysql {
                // It is true: the trigger of the child did write there.
                let req = Request { delete_new_rows: true, ..env.request(id, &env.last(id)) };
                let before = t.rows("SELECT n FROM n1151b_log").await;
                env.restore(&req).await;
                assert_ne!(t.rows("SELECT n FROM n1151b_log").await, before, "{kind:?}");
            }
        })
        .await;
    }
}

/// MySQL, a parent that is swapped whole (a trigger, another structure): its foreign keys don't
/// act, so deleting the new rows would leave the rows pointing at them. Refused, whatever the key
/// says; keeping them works, and so does the undo, whose default is to delete.
#[tokio::test]
async fn a_swapped_parent_does_not_leave_rows_behind() {
    use db_client_lib::commands::backup::{backup_restore_in, backup_undo_in, backup_undo_preview_in};
    for (rule, trigger) in [("ON DELETE CASCADE", true), ("ON DELETE SET NULL", true), ("", true), ("ON DELETE CASCADE", false)] {
        own_db(DbKind::Mysql, "a_swapped_parent_does_not_leave_rows_behind", async |env, id, _| {
            let what = format!("{rule} trigger={trigger}");
            let t = env.tab(id).await;
            for s in [
                "CREATE TABLE n1151b_p(id INTEGER PRIMARY KEY, v INTEGER)",
                &format!("CREATE TABLE n1151b_c(id INTEGER PRIMARY KEY, p INTEGER, FOREIGN KEY (p) REFERENCES n1151b_p(id) {rule})"),
                "INSERT INTO n1151b_p VALUES (1,1),(5,5)",
                "INSERT INTO n1151b_c VALUES (1,1)",
            ] {
                t.ok(s).await;
            }
            if trigger {
                t.ok("CREATE TRIGGER n1151b_t BEFORE UPDATE ON n1151b_p FOR EACH ROW SET NEW.v = NEW.v + 100").await;
            }
            t.run_backup("DELETE FROM n1151b_p WHERE id = 5", Choice::Skip).await.unwrap();
            t.run_backup("UPDATE n1151b_p SET v = 2", Choice::Auto).await.unwrap();
            if !trigger {
                t.ok("ALTER TABLE n1151b_p ADD COLUMN extra INTEGER").await;
            }
            let orphans = async || t.rows("SELECT count(*) FROM n1151b_c c LEFT JOIN n1151b_p p ON p.id = c.p WHERE c.p IS NOT NULL AND p.id IS NULL").await[0][0].clone();
            let all = async || (t.rows("SELECT id, v FROM n1151b_p ORDER BY id").await, t.rows("SELECT id, p FROM n1151b_c ORDER BY id").await);
            t.ok("INSERT INTO n1151b_p(id, v) VALUES (2,2)").await;
            let e = env.last(id);
            let keep = env.request(id, &e);
            let del = Request { delete_new_rows: true, confirm_rows: Some(1), confirm_uncounted: true, ..keep.clone() };
            // Nobody points at the new row: nothing in the way.
            let p = env.preview(&del).await;
            assert_eq!(p.refused, None, "{what}");
            // Somebody points at it after that look: said by the restore, which has changed nothing.
            t.ok("INSERT INTO n1151b_c VALUES (2,2),(3,2)").await;
            let (now, entries) = (all().await, env.list(id).len());
            let said = env.preview(&del).await.tables[0].cascade.iter().map(|c| (c.table.clone(), c.rows, c.action.clone())).collect::<Vec<_>>();
            assert_eq!(said, [("n1151b_c".to_owned(), None, "stops".to_owned())], "{what}");
            let x = backup_restore_in(&env.state, &Request { confirm_rows: Some(db_client_lib::backup::restore::rows_to_delete(&p)), ..del }).await.unwrap_err();
            assert_eq!(x.code.as_deref(), Some("BACKUP_LINKED_NOT_SAVED"), "{what}");
            assert!(x.message.contains("n1151b_p") && x.message.contains("n1151b_c") && x.message.contains("“保留”"), "{}", x.message);
            assert_eq!(all().await, now, "{what}");
            // No backup of a restore that didn't happen, no table of it.
            assert_eq!(env.list(id).len(), entries, "{what}");
            assert_eq!(t.rows("SELECT count(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE()").await, [["2"]], "{what}");
            // Kept: goes through.
            let out = env.restore(&keep).await;
            assert_eq!(t.rows("SELECT v FROM n1151b_p WHERE id = 1").await, [["1"]], "{what}");
            // The undo, right away: as it was.
            let before = out.before_id.unwrap();
            env.undo(id, &before).await;
            assert_eq!(all().await, now, "{what}");
            // And after somebody added rows: refused as it is by default, works with them kept.
            let before = env.restore(&keep).await.before_id.unwrap();
            t.ok("INSERT INTO n1151b_p(id, v) VALUES (3,3)").await;
            t.ok("INSERT INTO n1151b_c VALUES (9,3)").await;
            let p = backup_undo_preview_in(&env.state, id, &before, true).await.unwrap();
            let x = backup_undo_in(&env.state, id, &before, true, None, Some(db_client_lib::backup::restore::rows_to_delete(&p)), true).await.unwrap_err();
            assert_eq!(x.code.as_deref(), Some("BACKUP_LINKED_NOT_SAVED"), "{what}");
            assert_eq!(backup_undo_preview_in(&env.state, id, &before, false).await.unwrap().refused, None, "{what}");
            backup_undo_in(&env.state, id, &before, false, None, Some(0), false).await.unwrap_or_else(|x| panic!("{what}: {x}"));
            assert_eq!(t.rows("SELECT v FROM n1151b_p WHERE id = 1").await, [[now.0[0][1].as_str()]], "{what}");
            assert_eq!(orphans().await, "0", "{what}");
        })
        .await;
    }
}
