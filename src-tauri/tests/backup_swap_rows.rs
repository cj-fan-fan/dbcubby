//! MySQL, a restore that swaps a table whole with "delete the new rows": stopped exactly when a
//! row would be left pointing at nothing, whatever the server takes for the same value, and then
//! nothing has changed (1.15.1). Every case compares every table of the database.
//! Needs `TEST_MYSQL_URL` and `TEST_MYSQL_ROOT_URL`.

mod backup_common;

use std::collections::BTreeMap;

use backup_common::{own_db, Tab};
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::restore::{rows_to_delete, Method, Request};
use db_client_lib::commands::backup::{FileHook, backup_restore_in, backup_undo_in, backup_undo_preview_in};
use db_client_lib::drivers::DbKind;
use db_client_lib::transfer::job::{Decision, Job};
use db_client_lib::transfer::sqlfile::{run_hooked, SqlFileRequest};

/// What is expected of the restore.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Then {
    Works,
    Stops,
    /// Works, and says that the foreign key couldn't come along.
    LosesKey,
}
use Then::{LosesKey, Stops, Works};

struct Case {
    name: &'static str,
    setup: &'static [&'static str],
    change: &'static str,
    later: &'static [&'static str],
    then: Then,
}

const PC: &str = "CREATE TABLE c (id INT PRIMARY KEY, p INT, FOREIGN KEY (p) REFERENCES p (id) ON DELETE CASCADE)";
const P: &str = "CREATE TABLE p (id INT PRIMARY KEY, v INT)";

const CASES: &[Case] = &[
    Case { name: "the child writes the key in another case", setup: &["CREATE TABLE p (id VARCHAR(9) PRIMARY KEY, v INT)", "CREATE TABLE c (id INT PRIMARY KEY, p VARCHAR(9), FOREIGN KEY (p) REFERENCES p (id) ON DELETE CASCADE)", "INSERT INTO p VALUES ('a', 1), ('b', 2)", "INSERT INTO c VALUES (1, 'A'), (2, 'b')"], change: "UPDATE p SET v = 9", later: &["INSERT INTO p VALUES ('new', 50)"], then: Works },
    Case { name: "the same, and one points at the new row", setup: &["CREATE TABLE p (id VARCHAR(9) PRIMARY KEY, v INT)", "CREATE TABLE c (id INT PRIMARY KEY, p VARCHAR(9), FOREIGN KEY (p) REFERENCES p (id) ON DELETE CASCADE)", "INSERT INTO p VALUES ('a', 1), ('b', 2)", "INSERT INTO c VALUES (1, 'A'), (2, 'b')"], change: "UPDATE p SET v = 9", later: &["INSERT INTO p VALUES ('new', 50)", "INSERT INTO c VALUES (3, 'NEW')"], then: Stops },
    Case { name: "an accent less, no action", setup: &["CREATE TABLE p (id VARCHAR(9) PRIMARY KEY, v INT)", "CREATE TABLE c (id INT PRIMARY KEY, p VARCHAR(9), FOREIGN KEY (p) REFERENCES p (id))", "INSERT INTO p VALUES ('é', 1), ('b', 2)", "INSERT INTO c VALUES (1, 'e'), (2, 'b')"], change: "UPDATE p SET v = 9", later: &["INSERT INTO p VALUES ('new', 50)"], then: Works },
    Case { name: "trailing spaces", setup: &["CREATE TABLE p (id VARCHAR(9) COLLATE utf8mb4_general_ci PRIMARY KEY, v INT)", "CREATE TABLE c (id INT PRIMARY KEY, p VARCHAR(9) COLLATE utf8mb4_general_ci, FOREIGN KEY (p) REFERENCES p (id) ON DELETE CASCADE)", "INSERT INTO p VALUES ('a', 1), ('b', 2)", "INSERT INTO c VALUES (1, 'a  '), (2, 'b')"], change: "UPDATE p SET v = 9", later: &["INSERT INTO p VALUES ('new', 50)"], then: Works },
    Case { name: "0 and -0", setup: &["CREATE TABLE p (id DOUBLE PRIMARY KEY, v INT)", "CREATE TABLE c (id INT PRIMARY KEY, p DOUBLE, FOREIGN KEY (p) REFERENCES p (id) ON DELETE CASCADE)", "INSERT INTO p VALUES (0.1, 1), (0, 2)", "INSERT INTO c VALUES (1, 0.1), (2, -0e0)"], change: "UPDATE p SET v = 9", later: &["INSERT INTO p VALUES (50, 50)"], then: Works },
    Case { name: "a NULL in a key of two columns", setup: &["CREATE TABLE p (a INT, b INT, v INT, PRIMARY KEY (a, b))", "CREATE TABLE c (id INT PRIMARY KEY, a INT, b INT, FOREIGN KEY (a, b) REFERENCES p (a, b) ON DELETE CASCADE)", "INSERT INTO p VALUES (1, 1, 1), (2, 2, 2)", "INSERT INTO c VALUES (1, 1, 1), (2, 7, NULL), (3, NULL, 9)"], change: "UPDATE p SET v = 9", later: &["INSERT INTO p VALUES (50, 50, 50)"], then: Works },
    Case { name: "pointed at nothing before", setup: &[P, PC, "INSERT INTO p VALUES (1, 1), (2, 2)", "SET foreign_key_checks = 0", "INSERT INTO c VALUES (1, 1), (2, 77)", "SET foreign_key_checks = 1"], change: "UPDATE p SET v = 9", later: &["INSERT INTO p VALUES (50, 50)"], then: LosesKey },
    Case { name: "itself: new rows point at new rows", setup: &["CREATE TABLE p (id INT PRIMARY KEY, up INT, v INT, FOREIGN KEY (up) REFERENCES p (id) ON DELETE CASCADE)", "INSERT INTO p VALUES (1, NULL, 1), (2, 1, 2)"], change: "UPDATE p SET v = 9", later: &["INSERT INTO p VALUES (50, 1, 50), (51, 50, 51)", "UPDATE p SET up = 50 WHERE id = 2"], then: Works },
    Case { name: "child and parent in one backup", setup: &[P, PC, "INSERT INTO p VALUES (1, 1), (2, 2)", "INSERT INTO c VALUES (1, 1), (2, 2)"], change: "DELETE FROM p", later: &["INSERT INTO p VALUES (50, 50)", "INSERT INTO c VALUES (5, 50)"], then: Works },
    Case { name: "a child that had none then", setup: &[P, PC, "INSERT INTO p VALUES (1, 1), (2, 2)"], change: "UPDATE p SET v = 9", later: &["INSERT INTO p VALUES (50, 50)", "INSERT INTO c VALUES (5, 50)"], then: Stops },
    Case { name: "the column pointed at is new", setup: &[P, "CREATE TABLE c (id INT PRIMARY KEY, p INT)", "INSERT INTO p VALUES (1, 1), (2, 2)", "INSERT INTO c VALUES (1, NULL)"], change: "UPDATE p SET v = 9", later: &["INSERT INTO p VALUES (50, 50)", "ALTER TABLE p ADD COLUMN u INT UNIQUE", "UPDATE p SET u = id", "ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES p (u) ON DELETE CASCADE"], then: LosesKey },
    Case { name: "the column pointed at is new, one does", setup: &[P, "CREATE TABLE c (id INT PRIMARY KEY, p INT)", "INSERT INTO p VALUES (1, 1), (2, 2)", "INSERT INTO c VALUES (1, NULL)"], change: "UPDATE p SET v = 9", later: &["INSERT INTO p VALUES (50, 50)", "ALTER TABLE p ADD COLUMN u INT UNIQUE", "UPDATE p SET u = id", "UPDATE c SET p = 1", "ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES p (u) ON DELETE CASCADE"], then: Stops },
];

type Db = BTreeMap<String, Vec<Vec<String>>>;

async fn all(t: &Tab<'_>) -> Db {
    let mut out = BTreeMap::new();
    for r in t.rows("SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE()").await {
        out.insert(r[0].clone(), t.rows(&format!("SELECT * FROM `{}` ORDER BY 1, 2", r[0])).await);
    }
    out
}

/// Counts the rows that point at nothing, by the foreign keys there are now.
async fn pointing(t: &Tab<'_>) -> String {
    let mut sql = "SELECT 0".to_owned();
    for r in t.rows("SELECT TABLE_NAME, GROUP_CONCAT(CONCAT('p.', REFERENCED_COLUMN_NAME, ' = c.', COLUMN_NAME) SEPARATOR ' AND '), GROUP_CONCAT(CONCAT('c.', COLUMN_NAME, ' IS NOT NULL') SEPARATOR ' AND '), REFERENCED_TABLE_NAME FROM information_schema.KEY_COLUMN_USAGE WHERE TABLE_SCHEMA = DATABASE() AND REFERENCED_TABLE_NAME IS NOT NULL GROUP BY CONSTRAINT_NAME, TABLE_NAME, REFERENCED_TABLE_NAME").await {
        sql.push_str(&format!(" + (SELECT count(*) FROM {} c WHERE {} AND NOT EXISTS (SELECT 1 FROM {} p WHERE {}))", r[0], r[2], r[3], r[1]));
    }
    sql
}

#[tokio::test]
async fn stops_exactly_when_a_row_would_point_at_nothing() {
    own_db(DbKind::Mysql, "swap_rows", async |env, id, _| {
        let t = env.tab(id).await;
        for c in CASES {
            let what = c.name;
            t.ok("SET foreign_key_checks = 0").await;
            for r in t.rows("SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE()").await {
                t.ok(&format!("DROP TABLE `{}`", r[0])).await;
            }
            t.ok("SET foreign_key_checks = 1").await;
            for s in c.setup {
                t.ok(s).await;
            }
            // (What makes it a swap.)
            t.ok("CREATE TRIGGER tr BEFORE INSERT ON p FOR EACH ROW SET NEW.v = NEW.v + 0").await;
            t.run_backup(c.change, Choice::Auto).await.unwrap();
            let e = env.last(id);
            for s in c.later {
                t.ok(s).await;
            }
            let (was, orphans, entries) = (all(&t).await, pointing(&t).await, env.list(id).len());
            let bad = t.rows(&orphans).await;
            let del = Request { delete_new_rows: true, confirm_uncounted: true, ..env.request(id, &e) };
            let p = env.preview(&del).await;
            assert_eq!(p.refused, None, "{what}");
            assert!(p.tables.iter().any(|x| x.name == "p" && x.method == Method::Rebuild), "{what}");
            let r = backup_restore_in(&env.state, &Request { confirm: p.confirm_name.clone(), confirm_rows: Some(rows_to_delete(&p)), ..del }).await;
            match (c.then, r) {
                (Stops, Err(x)) => {
                    assert_eq!(x.code.as_deref(), Some("BACKUP_LINKED_NOT_SAVED"), "{what}: {x:?}");
                    assert_eq!(all(&t).await, was, "{what}");
                    assert_eq!(env.list(id).len(), entries, "{what}");
                }
                (Works | LosesKey, Ok(out)) => {
                    if !what.contains("is new") {
                        assert_eq!(t.rows(&orphans).await, bad, "{what}");
                    }
                    // (MySQL takes no foreign key back while a row points at nothing, nor one to a
                    // column that isn't there.)
                    assert_eq!(out.tables.iter().all(|d| d.lost.is_empty()), c.then == Works, "{what}: {out:?}");
                    let before = out.before_id.clone().unwrap();
                    let p = backup_undo_preview_in(&env.state, id, &before, true).await.unwrap();
                    backup_undo_in(&env.state, id, &before, true, p.confirm_name.clone(), Some(rows_to_delete(&p)), true).await.unwrap_or_else(|x| panic!("{what}: undo: {x:?}"));
                    assert_eq!(all(&t).await, was, "{what}: undo");
                }
                (then, r) => panic!("{what}: {then:?}, but {r:?}"),
            }
            if c.then == Stops {
                // Kept: goes through, and back again.
                env.restore(&env.request(id, &e)).await;
                assert!(t.rows("SELECT id FROM p").await.len() > 2, "{what}: kept");
            }
        }
    })
    .await;
}

/// Answers the question about a table over the limit.
struct RowsOnly;

impl db_client_lib::transfer::job::Sink for RowsOnly {
    fn progress(&self, _: &db_client_lib::transfer::job::Progress) {}
    fn ask(&self, _: db_client_lib::transfer::job::Question, answer: tokio::sync::oneshot::Sender<Decision>) {
        let _ = answer.send(Decision::RowsOnly);
    }
}

/// A child that is swapped in the same restore but keeps rows the backup doesn't have (it holds
/// only some of them): those are carried over into its new table, so they count as well.
#[tokio::test]
async fn rows_carried_over_count_too() {
    own_db(DbKind::Mysql, "swap_carried", async |env, id, _| {
        let t = env.tab(id).await;
        for s in [
            P,
            "CREATE TABLE c (id INT PRIMARY KEY, p INT, t LONGTEXT, FOREIGN KEY (p) REFERENCES p (id) ON DELETE CASCADE)",
            "INSERT INTO p VALUES (1, 1), (2, 2)",
            "INSERT INTO c VALUES (1, 1, REPEAT('x', 3000000)), (2, 2, ''), (3, NULL, '')",
            "ANALYZE TABLE c",
            "CREATE TRIGGER tp BEFORE INSERT ON p FOR EACH ROW SET NEW.v = NEW.v + 0",
            "CREATE TRIGGER tc BEFORE INSERT ON c FOR EACH ROW SET NEW.p = NEW.p",
        ] {
            t.ok(s).await;
        }
        // "Run SQL File": the small table whole, the one over the limit only the rows changed.
        env.set_limit_before(1);
        let file = env.dir.join("swap.sql");
        std::fs::write(&file, "UPDATE p SET v = 9;\nDELETE FROM c WHERE id = 2;\n").unwrap();
        let conn = env.state.open_dedicated(id, None).await.unwrap();
        let rel = conn.relational().unwrap().clone();
        let job = Job::new("n1151b", std::sync::Arc::new(RowsOnly));
        let hook = FileHook::new(&env.state, env.state.saved(id).await.unwrap(), rel.clone(), None, Choice::Auto, "swap.sql".into(), Some(job.clone()), true, false);
        let req: SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": file.to_string_lossy() })).unwrap();
        run_hooked(rel, DbKind::Mysql, &req, &job, Some(&hook)).await.unwrap();
        conn.base().close().await.unwrap();
        env.set_limit_before(200);
        let e = env.last(id);
        t.ok("INSERT INTO p VALUES (50, 50)").await;
        for (later, then) in [("INSERT INTO c VALUES (4, NULL, '')", Works), ("INSERT INTO c VALUES (5, 50, '')", Stops)] {
            t.ok(later).await;
            let was = all(&t).await;
            let del = Request { delete_new_rows: true, confirm_uncounted: true, ..env.request(id, &e) };
            let p = env.preview(&del).await;
            assert!(p.tables.iter().all(|x| x.method == Method::Rebuild && x.partial.is_some() == (x.name == "c")), "{:?}", p.tables.iter().map(|x| (&x.name, x.method, x.partial.is_some())).collect::<Vec<_>>());
            let r = backup_restore_in(&env.state, &Request { confirm: p.confirm_name.clone(), confirm_rows: Some(rows_to_delete(&p)), ..del }).await;
            assert_eq!(r.is_ok(), then == Works, "{later}: {r:?}");
            match r {
                Ok(_) => {
                    assert_eq!(t.rows(&pointing(&t).await).await, [["0"]]);
                    assert_eq!(all(&t).await["c"].len(), 4);
                    t.ok("INSERT INTO p VALUES (50, 50)").await;
                }
                Err(_) => assert_eq!(all(&t).await, was),
            }
        }
    })
    .await;
}

/// The collation (or the character set) of the columns a foreign key joins was changed since the
/// backup, as when a 5.7 database moves to 8: still restored, and stopped only for a row that
/// would point at nothing.
#[tokio::test]
async fn the_collation_changed_since() {
    own_db(DbKind::Mysql, "swap_collation", async |env, id, _| {
        let t = env.tab(id).await;
        let types = [
            ("utf8mb4 COLLATE utf8mb4_general_ci", "utf8mb4 COLLATE utf8mb4_0900_ai_ci"),
            ("utf8mb4 COLLATE utf8mb4_0900_ai_ci", "utf8mb4 COLLATE utf8mb4_unicode_ci"),
            ("utf8mb4 COLLATE utf8mb4_general_ci", "utf8mb4 COLLATE utf8mb4_bin"),
            ("latin1 COLLATE latin1_swedish_ci", "utf8mb4 COLLATE utf8mb4_0900_ai_ci"),
        ];
        for (from, to) in types {
            for both in [false, true] {
                for later in [None, Some("no row points at it"), Some("one does")] {
                    for delete_new_rows in [true, false] {
                        let what = format!("{from} -> {to}, both {both}, later {later:?}, delete {delete_new_rows}");
                        for s in ["SET foreign_key_checks = 0", "DROP TABLE IF EXISTS c, p", "SET foreign_key_checks = 1"] {
                            t.ok(s).await;
                        }
                        t.ok(&format!("CREATE TABLE p (id VARCHAR(9) PRIMARY KEY, v INT) CHARACTER SET {from}")).await;
                        t.ok(&format!("CREATE TABLE c (id VARCHAR(9) PRIMARY KEY, p VARCHAR(9), FOREIGN KEY (p) REFERENCES p (id) ON DELETE CASCADE) CHARACTER SET {from}")).await;
                        t.ok("INSERT INTO p VALUES ('a', 1), ('b', 2)").await;
                        t.ok(if to.ends_with("bin") { "INSERT INTO c VALUES ('x', 'a'), ('y', NULL)" } else { "INSERT INTO c VALUES ('x', 'A'), ('y', NULL)" }).await;
                        t.run_backup(if both { "DELETE FROM p" } else { "UPDATE p SET v = 9" }, Choice::Auto).await.unwrap();
                        let e = env.last(id);
                        assert_eq!(e.tables.len(), if both { 2 } else { 1 }, "{what}");
                        for s in ["SET foreign_key_checks = 0", &format!("ALTER TABLE p CONVERT TO CHARACTER SET {to}"), &format!("ALTER TABLE c CONVERT TO CHARACTER SET {to}"), "SET foreign_key_checks = 1"] {
                            t.ok(s).await;
                        }
                        if later.is_some() {
                            t.ok("INSERT INTO p VALUES ('new', 50)").await;
                        }
                        if later == Some("one does") {
                            t.ok("INSERT INTO c VALUES ('z', 'new')").await;
                        }
                        let (was, entries) = (all(&t).await, env.list(id).len());
                        let req = Request { delete_new_rows, confirm_uncounted: true, ..env.request(id, &e) };
                        let p = env.preview(&req).await;
                        assert!(p.refused.is_none() && p.tables.iter().all(|x| x.method == Method::Rebuild), "{what}: {p:?}");
                        let r = backup_restore_in(&env.state, &Request { confirm: p.confirm_name.clone(), confirm_rows: Some(rows_to_delete(&p)), ..req }).await;
                        if delete_new_rows && later == Some("one does") && !both {
                            assert_eq!(r.as_ref().err().and_then(|x| x.code.as_deref()), Some("BACKUP_LINKED_NOT_SAVED"), "{what}: {r:?}");
                            assert_eq!(all(&t).await, was, "{what}");
                            assert_eq!(env.list(id).len(), entries, "{what}");
                            continue;
                        }
                        let out = r.unwrap_or_else(|x| panic!("{what}: {x:?}"));
                        let rows = t.rows("SELECT id FROM p ORDER BY id").await.len();
                        assert_eq!(rows, if later.is_some() && !delete_new_rows { 3 } else { 2 }, "{what}");
                        let orphans = "SELECT count(*) FROM c WHERE p IS NOT NULL AND NOT EXISTS (SELECT 1 FROM p WHERE BINARY LOWER(p.id) = BINARY LOWER(c.p))";
                        assert_eq!(t.rows(orphans).await, [["0"]], "{what}");
                        let keys = "SELECT count(*) FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = DATABASE() AND DELETE_RULE = 'CASCADE'";
                        // (MySQL takes no foreign key between two collations: gone, and said so, with
                        // the parent alone.)
                        assert_eq!(t.rows(keys).await, [[if both { "1" } else { "0" }]], "{what}");
                        assert!(both || out.tables.iter().any(|d| !d.lost.is_empty()), "{what}: {out:?}");
                        let before = out.before_id.unwrap();
                        let p = backup_undo_preview_in(&env.state, id, &before, true).await.unwrap();
                        backup_undo_in(&env.state, id, &before, true, p.confirm_name.clone(), Some(rows_to_delete(&p)), true).await.unwrap_or_else(|x| panic!("{what}: undo: {x:?}"));
                        assert_eq!(all(&t).await, was, "{what}: undo");
                        assert_eq!(t.rows(keys).await, [["1"]], "{what}: undo");
                    }
                }
            }
        }
    })
    .await;
}

/// Two character sets MySQL can't compare: refused in words, nothing changed; restoring as new
/// tables works.
#[tokio::test]
async fn character_sets_that_cannot_be_compared() {
    own_db(DbKind::Mysql, "swap_charsets", async |env, id, _| {
        let t = env.tab(id).await;
        for s in [
            "CREATE TABLE p (id INT PRIMARY KEY, k VARCHAR(9) UNIQUE, v INT) CHARACTER SET latin1",
            "CREATE TABLE c (id INT PRIMARY KEY, k VARCHAR(9), FOREIGN KEY (k) REFERENCES p (k)) CHARACTER SET latin1",
            "INSERT INTO p (id, k) VALUES (1, 'a'), (2, 'b')",
            "INSERT INTO c VALUES (1, 'a')",
        ] {
            t.ok(s).await;
        }
        t.run_backup("UPDATE p SET v = 9", Choice::Auto).await.unwrap();
        let e = env.last(id);
        for s in ["SET foreign_key_checks = 0", "ALTER TABLE p CONVERT TO CHARACTER SET gbk", "ALTER TABLE c CONVERT TO CHARACTER SET gbk", "SET foreign_key_checks = 1", "INSERT INTO p VALUES (50, 'new', 1)"] {
            t.ok(s).await;
        }
        let (was, entries) = (all(&t).await, env.list(id).len());
        let del = Request { delete_new_rows: true, confirm_uncounted: true, ..env.request(id, &e) };
        let p = env.preview(&del).await;
        let x = backup_restore_in(&env.state, &Request { confirm: p.confirm_name.clone(), confirm_rows: Some(rows_to_delete(&p)), ..del }).await.unwrap_err();
        assert!(x.code.as_deref() == Some("BACKUP_LINKED_NOT_SAVED") && x.message.contains("字符集或排序规则不一样"), "{x:?}");
        assert_eq!((all(&t).await, env.list(id).len()), (was.clone(), entries));
        env.restore(&Request { as_new: true, ..env.request(id, &e) }).await;
        let now = all(&t).await;
        assert!(was.iter().all(|(k, v)| now.get(k) == Some(v)) && now.len() == was.len() + 1);
        env.restore(&env.request(id, &e)).await;
        assert_eq!(t.rows("SELECT count(*) FROM p").await, [["3"]]);
    })
    .await;
}

/// The key's collation was changed since the backup, and the old one and the one now don't agree
/// on which keys are the same: a row added since is carried over, or the database stops at a key
/// that is there twice. It never goes without a word.
#[tokio::test]
async fn keys_the_two_collations_take_for_different_rows() {
    own_db(DbKind::Mysql, "swap_keys_collation", async |env, id, _| {
        let t = env.tab(id).await;
        let everything = async || {
            let mut out = all(&t).await;
            for n in out.keys().cloned().collect::<Vec<_>>() {
                out.insert(format!("definition of {n}"), t.rows(&format!("SHOW CREATE TABLE `{n}`")).await);
            }
            out
        };
        let (cs, ci) = ("utf8mb4_0900_as_cs", "utf8mb4_0900_ai_ci");
        // The collation then and now, the key in the backup, the one added since, and whether the
        // new table (with the collation then) takes both.
        let cases = [
            (cs, ci, "B", "b", true),
            (cs, ci, "e", "é", true),
            (cs, ci, "é", "e", true),
            (ci, "utf8mb4_general_ci", "a", "a ", true),
            (cs, "utf8mb4_general_ci", "a", "A ", true),
            ("utf8mb4_bin", "utf8mb4_0900_bin", "B", "b", true),
            ("utf8mb4_0900_bin", "utf8mb4_bin", "B", "b", true),
            ("utf8mb4_0900_bin", "utf8mb4_bin", "a", "a ", true),
            ("utf8mb4_bin", ci, "B", "b", true),
            // (The character set too.)
            ("utf8mb3_bin", ci, "B", "b", true),
            ("latin1_general_cs", ci, "B", "b", true),
            (ci, "utf8mb3_general_ci", "ß", "ss", false),
            (ci, cs, "B", "b", false),
            (ci, "utf8mb4_bin", "e", "é", false),
            ("utf8mb4_general_ci", ci, "a", "a ", false),
            ("utf8mb4_bin", "utf8mb4_0900_bin", "a", "a ", false),
        ];
        for (from, to, old, new, fits) in cases {
            for pair in [false, true] {
                for child in [false, true] {
                    for delete_new_rows in [false, true] {
                        let what = format!("{from} -> {to}, {old:?} and {new:?}, two columns {pair}, child {child}, delete {delete_new_rows}");
                        for s in ["SET foreign_key_checks = 0", "DROP TABLE IF EXISTS c, p", "SET foreign_key_checks = 1"] {
                            t.ok(s).await;
                        }
                        t.ok(&format!("CREATE TABLE p (id VARCHAR(9) COLLATE {from}, n INT, v INT, PRIMARY KEY (id{}))", if pair { ", n" } else { "" })).await;
                        t.ok(&format!("INSERT INTO p VALUES ('{old}', 1, 1), ('z', 1, 2)")).await;
                        t.run_backup("UPDATE p SET v = v + 10", Choice::Auto).await.unwrap();
                        let e = env.last(id);
                        // (Both of them aren't possible now, unless the new one is in the old's place.)
                        t.ok("DELETE FROM p WHERE v = 11").await;
                        t.ok(&format!("ALTER TABLE p MODIFY id VARCHAR(9) COLLATE {to}")).await;
                        t.ok(&format!("INSERT INTO p VALUES ('{new}', 1, 50), ('more', 1, 51)")).await;
                        if child {
                            let (cols, to_cols) = if pair { ("p, n", "id, n") } else { ("p", "id") };
                            t.ok(&format!("CREATE TABLE c (id INT PRIMARY KEY, p VARCHAR(9) COLLATE {to}, n INT, KEY ({cols}), FOREIGN KEY ({cols}) REFERENCES p ({to_cols}))")).await;
                            t.ok(&format!("INSERT INTO c VALUES (1, '{new}', 1), (2, 'z', 1)")).await;
                        }
                        let was = everything().await;
                        let req = Request { delete_new_rows, confirm_uncounted: true, ..env.request(id, &e) };
                        let p = env.preview(&req).await;
                        assert!(p.refused.is_none() && p.tables[0].method == Method::Rebuild, "{what}: {p:?}");
                        let r = backup_restore_in(&env.state, &Request { confirm: p.confirm_name.clone(), confirm_rows: Some(rows_to_delete(&p)), ..req }).await;
                        let out = match r {
                            Ok(out) => out,
                            Err(x) if delete_new_rows => {
                                assert!(child && x.code.as_deref() == Some("BACKUP_LINKED_NOT_SAVED"), "{what}: {x:?}");
                                assert_eq!(everything().await, was, "{what}");
                                continue;
                            }
                            Err(x) => {
                                assert!(!fits && x.message.contains("Duplicate entry"), "{what}: {x:?}");
                                assert_eq!(everything().await, was, "{what}");
                                continue;
                            }
                        };
                        assert!(fits || delete_new_rows, "{what}: {:?}", t.rows("SELECT * FROM p").await);
                        let mut have: Vec<String> = t.rows("SELECT id, v FROM p").await.into_iter().map(|r| r.join("|")).collect();
                        have.sort();
                        let mut want = vec![format!("{old}|1"), "z|2".to_owned()];
                        if !delete_new_rows {
                            want.extend([format!("{new}|50"), "more|51".to_owned()]);
                        }
                        want.sort();
                        assert_eq!(have, want, "{what}");
                        let before = out.before_id.unwrap();
                        let p = backup_undo_preview_in(&env.state, id, &before, true).await.unwrap();
                        backup_undo_in(&env.state, id, &before, true, p.confirm_name.clone(), Some(rows_to_delete(&p)), true).await.unwrap_or_else(|x| panic!("{what}: undo: {x:?}"));
                        assert_eq!(everything().await, was, "{what}: undo");
                    }
                }
            }
        }
    })
    .await;
}
