//! SQLite tables whose key isn't INTEGER PRIMARY KEY (their hidden
//! rowid may be another row's by the time of the restore), what a rows backup says it holds,
//! and which databases to take snapshots of first.
#![allow(clippy::all, clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::disallowed_methods)]

mod backup_common;
use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::model::Content;
use db_client_lib::backup::restore::{rows_to_delete, ItemKind, Method};
use db_client_lib::commands::backup::{backup_preview_in, backup_restore_in};
use db_client_lib::drivers::DbKind;

type Rows = Vec<Vec<String>>;

/// Restores the last backup; `delete_new`: the rows added since go.
async fn restore(env: &Env, id: &str, entry: &db_client_lib::backup::model::Entry, delete_new: bool) -> String {
    let mut req = env.request(id, entry);
    req.delete_new_rows = delete_new;
    let p = backup_preview_in(&env.state, &req).await.unwrap();
    req.confirm_rows = Some(rows_to_delete(&p));
    backup_restore_in(&env.state, &req).await.unwrap_or_else(|e| panic!("restore: {e}")).before_id.unwrap()
}

/// Five ways a rowid gets taken, on TEXT, INT and two-column keys: backup,
/// change, restore, undo, restore again, rows kept and deleted.
#[tokio::test]
async fn sqlite_rowid_taken() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let t = env.tab(&id).await;
    let kinds: [(&str, &str, [&str; 5]); 3] = [
        ("text", "CREATE TABLE p(k TEXT PRIMARY KEY, w TEXT, v)", ["'a'", "'b'", "'c'", "'y'", "'z'"]),
        ("int", "CREATE TABLE p(k INT PRIMARY KEY, w TEXT, v)", ["1", "2", "3", "25", "26"]),
        ("two", "CREATE TABLE p(k TEXT, w TEXT, v, PRIMARY KEY(k, w))", ["'a'", "'b'", "'c'", "'y'", "'z'"]),
    ];
    let all_keys = |name: &str| match name {
        "int" => "UPDATE p SET k = k + 100",
        "two" => "UPDATE p SET k = k || 'x', w = w || 'x'",
        _ => "UPDATE p SET k = k || 'x'",
    };
    for (name, ddl, [a, b, c, y, z]) in kinds {
        let cases: Vec<(&str, String, Vec<String>)> = vec![
            ("one key", format!("UPDATE p SET k = {z} WHERE k = {a}"), vec![]),
            ("last row gone, another added", format!("DELETE FROM p WHERE k = {c}"), vec![format!("INSERT INTO p VALUES ({z}, 'n', 9)")]),
            ("all gone, two added", "DELETE FROM p".into(), vec![format!("INSERT INTO p VALUES ({z}, 'n', 9)"), format!("INSERT INTO p VALUES ({y}, 'n', 8)")]),
            ("all keys", all_keys(name).into(), vec![]),
            ("part of a key", if name == "two" { format!("UPDATE p SET w = 'other' WHERE k = {b}") } else { format!("UPDATE p SET k = {y} WHERE k = {b}") }, vec![]),
            // The old rows are there again in another order: every rowid is another row's.
            ("all gone, the same again", "DELETE FROM p".into(), vec![format!("INSERT INTO p VALUES ({c}, 'u', 3)"), format!("INSERT INTO p VALUES ({a}, 'u', 1)"), format!("INSERT INTO p VALUES ({b}, 'u', 2)")]),
        ];
        for (what, change, between) in cases {
            for delete_new in [true, false] {
                let at = format!("{name} | {what} | delete_new {delete_new}");
                t.ok("DROP TABLE IF EXISTS p").await;
                t.ok(ddl).await;
                t.ok(&format!("INSERT INTO p VALUES ({a}, 'u', 1), ({b}, 'u', 2), ({c}, 'u', 3)")).await;
                let sel = "SELECT k, w, v FROM p ORDER BY 1, 2";
                let with_rowid = "SELECT rowid, k, w, v FROM p ORDER BY 2, 3";
                let was: Rows = t.rows(sel).await;
                let ids = t.rows(with_rowid).await;
                t.run_backup(&change, Choice::Auto).await.unwrap();
                let entry = env.last(&id);
                for s in &between {
                    t.ok(s).await;
                }
                let changed = t.rows(sel).await;
                // Kept: the rows added since, beside the ones that come back.
                let mut want = was.clone();
                let partial = entry.tables[0].partial;
                if !delete_new || partial {
                    // (Rows whose key changed go back to the old one where the backup has the
                    // changed rows; one of the whole table has them as rows added: 19.5.)
                    let key = |r: &Vec<String>| if name == "two" { r[..2].to_vec() } else { r[..1].to_vec() };
                    let new = |r: &&Vec<String>| if partial { r[2] == "9" || r[2] == "8" } else { !was.iter().any(|w| key(w) == key(r)) };
                    want.extend(changed.iter().filter(new).cloned().collect::<Rows>());
                }
                let mut entry = entry;
                for round in 0..3 {
                    let before = restore(&env, &id, &entry, delete_new).await;
                    let mut now = t.rows(sel).await;
                    now.sort();
                    let mut want = want.clone();
                    want.sort();
                    assert_eq!(now, want, "{at}: round {round}");
                    if delete_new && !entry.tables[0].partial {
                        assert_eq!(t.rows(with_rowid).await, ids, "{at}: the rowids were free once the new rows went");
                    }
                    env.undo(&id, &before).await;
                    assert_eq!(t.rows(sel).await, changed, "{at}: undone, round {round}");
                    entry = env.list(&id).into_iter().find(|e| e.id == entry.id).unwrap();
                }
            }
        }
    }
}

/// A row goes back under its own rowid while that is free, also when rows wait for each
/// other's; one held by a row that stays is left to it.
#[tokio::test]
async fn sqlite_rowid_kept_when_free() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let t = env.tab(&id).await;
    t.ok("CREATE TABLE p(k TEXT PRIMARY KEY, v)").await;
    let ids = async || t.rows("SELECT k, rowid FROM p ORDER BY k").await;
    t.ok("INSERT INTO p(rowid, k, v) VALUES (10,'a',1),(20,'b',2),(30,'c',3),(40,'d',4),(50,'e',5)").await;
    t.run_backup("DELETE FROM p", Choice::Auto).await.unwrap();
    let entry = env.last(&id);
    // a and b swapped; c waits for d, d for a rowid the new row x has; e is gone.
    t.ok("INSERT INTO p(rowid, k, v) VALUES (20,'a',1),(10,'b',2),(40,'c',3),(1,'d',4),(50,'x',0)").await;
    let before = restore(&env, &id, &entry, false).await;
    let now = ids().await;
    let want: Vec<(&str, &str)> = vec![("a", "10"), ("b", "20"), ("c", "30"), ("d", "40"), ("x", "50")];
    assert_eq!(now.iter().filter(|r| r[0] != "e").map(|r| (r[0].as_str(), r[1].as_str())).collect::<Vec<_>>(), want);
    let e: i64 = now.iter().find(|r| r[0] == "e").unwrap()[1].parse().unwrap();
    assert!(![10, 20, 30, 40, 50].contains(&e), "{e}");
    assert_eq!(t.rows("SELECT k, v FROM p ORDER BY k").await, [["a", "1"], ["b", "2"], ["c", "3"], ["d", "4"], ["e", "5"], ["x", "0"]]);
    env.undo(&id, &before).await;
    assert_eq!(ids().await, [["a", "20"], ["b", "10"], ["c", "40"], ["d", "1"], ["x", "50"]]);
    assert_eq!(t.rows("SELECT count(*) FROM temp.sqlite_master").await, [["0"]]);
}

/// Rows with a NULL key turned up after the backup: the undo tells rows apart by rowid then,
/// and still puts back what was there.
#[tokio::test]
async fn sqlite_rowid_null_keys_since() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let t = env.tab(&id).await;
    for delete_new in [false, true] {
        t.ok("DROP TABLE IF EXISTS p").await;
        t.ok("CREATE TABLE p(k TEXT PRIMARY KEY, v)").await;
        t.ok("INSERT INTO p VALUES ('a',1),('b',2),('c',3)").await;
        t.run_backup("DELETE FROM p", Choice::Auto).await.unwrap();
        let entry = env.last(&id);
        t.ok("INSERT INTO p VALUES ('z',9),(NULL,8),('a',7),(NULL,6)").await;
        let sel = "SELECT k, v FROM p ORDER BY k, v";
        let changed = t.rows(sel).await;
        for _ in 0..2 {
            let before = restore(&env, &id, &entry, delete_new).await;
            let now = t.rows("SELECT k, v FROM p WHERE k < 'm' ORDER BY k").await;
            assert_eq!(now, [["a", "1"], ["b", "2"], ["c", "3"]]);
            assert_eq!(t.rows("SELECT count(*) FROM p").await, [[if delete_new { "3" } else { "6" }]]);
            env.undo(&id, &before).await;
            assert_eq!(t.rows(sel).await, changed, "delete_new {delete_new}");
        }
    }
}

/// The table rebuilt (a column was added since), rows added since carried over.
#[tokio::test]
async fn sqlite_rowid_taken_rebuild() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let t = env.tab(&id).await;
    t.ok("CREATE TABLE p(k TEXT PRIMARY KEY, v)").await;
    t.ok("INSERT INTO p VALUES ('a',1),('b',2),('c',3)").await;
    t.run_backup("DELETE FROM p", Choice::Auto).await.unwrap();
    let entry = env.last(&id);
    t.ok("INSERT INTO p VALUES ('y',8),('z',9)").await;
    t.ok("ALTER TABLE p ADD COLUMN extra TEXT").await;
    let req = env.request(&id, &entry);
    assert_eq!(env.preview(&req).await.tables[0].method, Method::Rebuild);
    let before = env.restore(&req).await.before_id.unwrap();
    assert_eq!(t.rows("SELECT k, v FROM p ORDER BY k").await, [["a", "1"], ["b", "2"], ["c", "3"], ["y", "8"], ["z", "9"]]);
    env.undo(&id, &before).await;
    assert_eq!(t.rows("SELECT k, v FROM p ORDER BY k").await, [["y", "8"], ["z", "9"]]);
    env.restore(&env.request(&id, &entry)).await;
    assert_eq!(t.rows("SELECT count(*) FROM p").await, [["5"]]);
}

/// Where the rowid is the key, or there is none, nothing is different: no key, INTEGER PRIMARY
/// KEY, WITHOUT ROWID, a NULL in the key, a column of one's own called `rowid`.
#[tokio::test]
async fn sqlite_rowid_other_tables() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let t = env.tab(&id).await;
    for (ddl, data, change, between, want) in [
        ("CREATE TABLE p(k TEXT, v)", "('a',1),('b',2),('c',3)", "UPDATE p SET v = 0 WHERE k = 'b'", "SELECT 1", "1,a,1|2,b,2|3,c,3"),
        ("CREATE TABLE p(k INTEGER PRIMARY KEY, v)", "(1,1),(2,2),(3,3)", "DELETE FROM p WHERE k = 3", "INSERT INTO p VALUES (9,9)", "1,1,1|2,2,2|3,3,3|9,9,9"),
        ("CREATE TABLE p(k TEXT PRIMARY KEY, v)", "(NULL,1),(NULL,2),('c',3)", "UPDATE p SET v = 0 WHERE k IS NULL", "SELECT 1", "1,∅,1|2,∅,2|3,c,3"),
    ] {
        t.ok("DROP TABLE IF EXISTS p").await;
        t.ok(ddl).await;
        t.ok(&format!("INSERT INTO p VALUES {data}")).await;
        t.run_backup(change, Choice::Auto).await.unwrap();
        let entry = env.last(&id);
        t.rows("SELECT 1").await;
        if between != "SELECT 1" {
            t.ok(between).await;
        }
        let sel = "SELECT rowid, * FROM p ORDER BY 1";
        let changed = t.rows(sel).await;
        let before = env.restore(&env.request(&id, &entry)).await.before_id.unwrap();
        let text = |r: Rows| r.iter().map(|r| r.join(",")).collect::<Vec<_>>().join("|");
        assert_eq!(text(t.rows(sel).await).to_uppercase(), want.to_uppercase(), "{ddl}");
        env.undo(&id, &before).await;
        assert_eq!(t.rows(sel).await, changed, "{ddl}");
    }
    // A column that is really called rowid is data: compared and put back.
    for ddl in ["CREATE TABLE p(k TEXT PRIMARY KEY, rowid INTEGER)", "CREATE TABLE p(k TEXT PRIMARY KEY, rowid INTEGER) WITHOUT ROWID"] {
        t.ok("DROP TABLE IF EXISTS p").await;
        t.ok(ddl).await;
        t.ok("INSERT INTO p VALUES ('a',7),('b',7)").await;
        t.run_backup("UPDATE p SET rowid = 8 WHERE k = 'b'", Choice::Auto).await.unwrap();
        let entry = env.last(&id);
        let req = env.request(&id, &entry);
        assert_eq!(env.preview(&req).await.tables[0].changed_rows, Some(1), "{ddl}");
        env.restore(&req).await;
        assert_eq!(t.rows("SELECT k, rowid FROM p ORDER BY k").await, [["a", "7"], ["b", "7"]], "{ddl}");
    }
}

/// A full-text index that reads the table by rowid finds the right rows after a restore that
/// gave a row another rowid, and after its undo; the preview says it is built again.
#[tokio::test]
async fn sqlite_rowid_full_text() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let t = env.tab(&id).await;
    for s in [
        "CREATE TABLE docs(k TEXT PRIMARY KEY, body TEXT)",
        "CREATE VIRTUAL TABLE docs_fts USING fts5(body, content='docs')",
        "CREATE TRIGGER docs_i AFTER INSERT ON docs BEGIN INSERT INTO docs_fts(rowid, body) VALUES (new.rowid, new.body); END",
        "CREATE TRIGGER docs_d AFTER DELETE ON docs BEGIN INSERT INTO docs_fts(docs_fts, rowid, body) VALUES ('delete', old.rowid, old.body); END",
        "INSERT INTO docs VALUES ('a','apple pie'),('b','banana bread'),('c','cherry cake')",
    ] {
        t.ok(s).await;
    }
    let find = async |w: &str| t.rows(&format!("SELECT d.k, d.body FROM docs_fts f JOIN docs d ON d.rowid = f.rowid WHERE docs_fts MATCH '{w}'")).await;
    t.run_backup("DELETE FROM docs WHERE k = 'c'", Choice::Auto).await.unwrap();
    let entry = env.last(&id);
    t.ok("INSERT INTO docs VALUES ('z','zucchini soup')").await;
    for _ in 0..2 {
        let req = env.request(&id, &entry);
        let p = env.preview(&req).await;
        let said = |items: &[db_client_lib::backup::restore::Item]| items.iter().any(|i| i.kind == ItemKind::SearchIndex && i.name == "docs_fts");
        assert!(said(&p.tables[0].rebuild), "{:?}", p.tables[0].rebuild);
        let out = env.restore(&req).await;
        assert!(said(&out.tables[0].rebuilt));
        for (w, k) in [("apple", "a"), ("cherry", "c"), ("zucchini", "z")] {
            let r = find(w).await;
            assert_eq!((r.len(), r[0][0].as_str(), r[0][1].contains(w)), (1, k, true), "{w}: {r:?}");
        }
        t.ok("INSERT INTO docs_fts(docs_fts, rank) VALUES ('integrity-check', 1)").await;
        env.undo(&id, out.before_id.as_deref().unwrap()).await;
        assert_eq!(find("zucchini").await.len(), 1);
        assert_eq!(find("cherry").await.len(), 0);
        t.ok("INSERT INTO docs_fts(docs_fts, rank) VALUES ('integrity-check', 1)").await;
    }
    // The triggers are still there and work.
    t.ok("INSERT INTO docs VALUES ('n','nectarine')").await;
    assert_eq!(find("nectarine").await, [["n", "nectarine"]]);
}

/// A table without a key next to others backed up by their rows: the backup is one of
/// rows (1.14.0 reads that), and each table says whether it is whole.
#[tokio::test]
async fn rows_and_whole_tables() {
    for kind in [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql] {
        own_db(kind, "rows_and_whole_tables", async |env, id, _| {
            let t = env.tab(id).await;
            t.ok("CREATE TABLE p(id INTEGER PRIMARY KEY, v INTEGER)").await;
            t.ok("CREATE TABLE c(p INTEGER, v INTEGER, FOREIGN KEY (p) REFERENCES p(id) ON DELETE CASCADE)").await;
            t.ok("INSERT INTO p VALUES (1,1),(2,2)").await;
            t.ok("INSERT INTO c VALUES (1,1),(2,2)").await;
            if kind == DbKind::Sqlite {
                // (SQLite's rowid is a key.)
                return;
            }
            t.run_backup("DELETE FROM p WHERE id = 1", Choice::Auto).await.unwrap();
            let e = env.last(id);
            assert_eq!(e.content, Content::Rows);
            let mut got: Vec<(&str, bool, bool)> = e.tables.iter().map(|t| (t.name.as_str(), t.partial, t.structure_only)).collect();
            got.sort();
            assert_eq!(got, [("c", false, false), ("p", true, false)], "{kind:?}");
        })
        .await;
    }
}

/// Every database the change touches is named, so that each can get a snapshot; a SQLite
/// file can be opened on its own and its snapshot holds its tables, `temp` has no file.
#[tokio::test]
async fn databases_to_snapshot() {
    let dbs = |e: &db_client_lib::error::DbError| e.data.as_ref().unwrap()["backupPlan"]["databases"].clone();
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let t = env.tab(&id).await;
    let file = env.dir.join("att.sqlite").display().to_string();
    rusqlite::Connection::open(&file).unwrap().execute_batch("CREATE TABLE q(id INTEGER PRIMARY KEY, v); INSERT INTO q VALUES (1,'att')").unwrap();
    t.ok(&format!("ATTACH '{file}' AS x")).await;
    t.ok("CREATE TABLE p(id INTEGER PRIMARY KEY, v)").await;
    t.ok("CREATE TEMP TABLE tp(id INTEGER PRIMARY KEY)").await;
    let refused = async |sql: &str| dbs(&t.run_backup(sql, Choice::Auto).await.unwrap_err());
    let same_file = |v: &serde_json::Value, f: &str| std::fs::canonicalize(v.as_str().unwrap()).unwrap() == std::fs::canonicalize(f).unwrap();
    let d = refused("DELETE FROM x.q WHERE id = 1").await;
    assert_eq!((d.as_array().unwrap().len(), &d[0]["name"], &d[0]["current"]), (1, &"x".into(), &false.into()));
    assert!(same_file(&d[0]["file"], &file));
    let d = refused("DELETE FROM p; DELETE FROM x.q; DELETE FROM temp.tp").await;
    let names: Vec<&str> = d.as_array().unwrap().iter().map(|x| x["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["main", "x", "temp"]);
    assert_eq!((&d[0]["current"], &d[2]["file"]), (&true.into(), &"".into()));
    // What the hint says to do.
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(file.clone());
    let other = env.add(cfg, None).await;
    db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, &other).await.unwrap();
    db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, &id).await.unwrap();
    assert_eq!((env.last(&other).tables[0].name.as_str(), env.last(&other).tables[0].rows), ("q", 1));
    assert_eq!(env.last(&id).tables[0].name, "p");
    own_db(DbKind::Mysql, "databases_to_snapshot", async |env, id, db| {
        let t = env.tab(id).await;
        let two = format!("{db}_2");
        t.ok("CREATE TABLE a(id INTEGER PRIMARY KEY)").await;
        t.ok(&format!("CREATE TABLE {two}.b(id INTEGER PRIMARY KEY, a INTEGER, FOREIGN KEY (a) REFERENCES {db}.a(id) ON DELETE CASCADE)")).await;
        t.ok("INSERT INTO a VALUES (1)").await;
        let e = t.run_backup("DELETE FROM a", Choice::Auto).await.unwrap_err();
        assert_eq!(dbs(&e), serde_json::json!([{ "name": db, "current": true }, { "name": two, "current": false }]));
        t.ok(&format!("DROP TABLE {two}.b")).await;
    })
    .await;
}

/// 1.15.1: SQLite's triggers are dropped while the rows go back. They are put back as they are now
/// (not as the backup has them) and aren't listed as rebuilt, let alone as lost; one that was
/// dropped since the backup comes from the backup.
#[tokio::test]
async fn sqlite_triggers_are_not_called_lost() {
    for changed in [false, true] {
        let env = Env::new();
        let id = env.sqlite_conn().await;
        let t = env.tab(&id).await;
        for s in [
            "CREATE TABLE p(id INTEGER PRIMARY KEY, v TEXT)",
            "CREATE TABLE log(x TEXT)",
            "CREATE TRIGGER p_i AFTER INSERT ON p BEGIN INSERT INTO log VALUES ('old ' || new.id); END",
            "CREATE TRIGGER p_gone AFTER UPDATE ON p BEGIN INSERT INTO log VALUES ('upd ' || new.id); END",
            "INSERT INTO p VALUES (1,'a'),(2,'b')",
        ] {
            t.ok(s).await;
        }
        t.run_backup("DELETE FROM p WHERE id = 2", Choice::Auto).await.unwrap();
        let entry = env.last(&id);
        t.ok("DROP TRIGGER p_i").await;
        t.ok("CREATE TRIGGER p_i AFTER INSERT ON p BEGIN INSERT INTO log VALUES ('new ' || new.id); END").await;
        t.ok("DROP TRIGGER p_gone").await;
        if changed {
            t.ok("ALTER TABLE p ADD COLUMN extra TEXT").await;
            t.ok("DROP TABLE log").await;
            t.ok("CREATE TABLE log(x TEXT)").await;
        }
        t.ok("DELETE FROM log").await;
        let out = env.restore(&env.request(&id, &entry)).await;
        let names = |v: &[db_client_lib::backup::restore::Item]| v.iter().map(|i| i.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&out.tables[0].lost), Vec::<String>::new(), "{changed}");
        assert_eq!(names(&out.tables[0].rebuilt), ["p_gone"], "{changed}");
        assert_eq!(t.rows("SELECT count(*) FROM log").await, [["0"]]);
        t.ok("INSERT INTO p(id, v) VALUES (3,'c')").await;
        t.ok("UPDATE p SET v = 'd' WHERE id = 3").await;
        assert_eq!(t.rows("SELECT x FROM log ORDER BY x").await, [["new 3"], ["upd 3"]], "{changed}");
    }
}

/// 1.15.1: the full-text tables of an INTEGER PRIMARY KEY table, of a table without a key and
/// behind two views are built again; those that keep their own text, or none, are said not to be.
#[tokio::test]
async fn sqlite_full_text_of_every_kind() {
    use db_client_lib::backup::restore::Item;
    for key in ["id INTEGER PRIMARY KEY, body TEXT", "id INTEGER, body TEXT"] {
        let env = Env::new();
        let id = env.sqlite_conn().await;
        let t = env.tab(&id).await;
        t.ok(&format!("CREATE TABLE docs({key})")).await;
        t.ok("CREATE TABLE other(a TEXT)").await;
        for s in [
            "CREATE VIEW v1 AS SELECT rowid AS rid, body FROM docs",
            "CREATE VIEW v2 AS SELECT rid, body FROM v1",
            "CREATE VIRTUAL TABLE ext USING fts5(body, content='docs')",
            "CREATE VIRTUAL TABLE deep USING fts5(body, content='v2', content_rowid='rid')",
            "CREATE VIRTUAL TABLE own USING fts5(body)",
            "CREATE VIRTUAL TABLE own4 USING fts4(body)",
            "CREATE VIRTUAL TABLE none USING fts5(body, content='')",
            "CREATE VIRTUAL TABLE far USING fts5(a, content='other')",
            "CREATE VIRTUAL TABLE unrelated USING fts5(a)",
            "CREATE TRIGGER docs_i AFTER INSERT ON docs BEGIN INSERT INTO ext(rowid, body) VALUES (new.rowid, new.body); \
             INSERT INTO deep(rowid, body) VALUES (new.rowid, new.body); INSERT INTO \"own\"(rowid, body) VALUES (new.rowid, new.body); \
             INSERT INTO own4(docid, body) VALUES (new.rowid, new.body); INSERT INTO none(rowid, body) VALUES (new.rowid, new.body); END",
            "CREATE TRIGGER docs_d AFTER DELETE ON docs BEGIN INSERT INTO ext(ext, rowid, body) VALUES ('delete', old.rowid, old.body); \
             INSERT INTO deep(deep, rowid, body) VALUES ('delete', old.rowid, old.body); DELETE FROM own WHERE rowid = old.rowid; DELETE FROM own4 WHERE docid = old.rowid; \
             INSERT INTO none(none, rowid, body) VALUES ('delete', old.rowid, old.body); END",
            "INSERT INTO docs VALUES (1,'apple pie'),(2,'banana bread'),(3,'cherry cake')",
        ] {
            t.ok(s).await;
        }
        t.run_backup("DELETE FROM docs WHERE id = 3", Choice::Auto).await.unwrap();
        let entry = env.last(&id);
        let req = env.request(&id, &entry);
        let names = |v: &[Item]| v.iter().filter(|i| i.kind == ItemKind::SearchIndex).map(|i| i.name.clone()).collect::<Vec<_>>();
        let p = env.preview(&req).await;
        assert_eq!((names(&p.tables[0].rebuild), names(&p.tables[0].lost)), (vec!["deep".into(), "ext".into()], vec!["none".into(), "own".into(), "own4".into()]), "{key}");
        let out = env.restore(&req).await;
        assert_eq!((names(&out.tables[0].rebuilt), names(&out.tables[0].lost)), (vec!["deep".into(), "ext".into()], vec!["none".into(), "own".into(), "own4".into()]), "{key}");
        for (f, n) in [("ext", "1"), ("deep", "1"), ("own", "0"), ("none", "0")] {
            assert_eq!(t.rows(&format!("SELECT count(*) FROM {f} WHERE {f} MATCH 'cherry'")).await, [[n]], "{key} {f}");
        }
        t.ok("INSERT INTO ext(ext, rank) VALUES ('integrity-check', 1)").await;
        env.undo(&id, out.before_id.as_deref().unwrap()).await;
        assert_eq!(t.rows("SELECT count(*) FROM ext WHERE ext MATCH 'cherry'").await, [["0"]], "{key}");
    }
}
