//! 1.15.2: a name with a line break in it ("x\nDROP TABLE victim;-- ") stays in its comment in
//! every `.sql` file the app writes. Really written out of a database with such names and loaded
//! into another one, whose table of that name is still there afterwards.
//!
//! PostgreSQL: `TEST_PG_URL`; MySQL: `TEST_MYSQL_URL` and `TEST_MYSQL_ROOT_URL`.
#![allow(clippy::disallowed_methods)]

mod backup_common;

use std::sync::Arc;

use backup_common::{own_db, short, Env, Tab};
use db_client_lib::backup::before::Choice;
use db_client_lib::commands::backup::{backup_export_in, backup_snapshot_now_in};
use db_client_lib::drivers::{AnyConnection, DbKind, RelationalConnection};
use db_client_lib::store::config::ConnectionConfig;
use db_client_lib::transfer::dump::{self, Content, DumpRequest};
use db_client_lib::transfer::job::{Decision, Job, Quiet, Summary};
use db_client_lib::transfer::sqlfile::{run, SqlFileRequest};

const BREAKS: [&str; 3] = ["\n", "\r", "\r\n"];

fn evil(what: &str, nl: &str) -> String {
    format!("{what}{nl}DROP TABLE victim;-- x")
}

async fn open(env: &Env, id: &str, db: Option<&str>) -> Arc<dyn RelationalConnection> {
    match env.state.open_dedicated(id, db).await.unwrap() {
        AnyConnection::Relational(c) => c,
        _ => panic!("not relational"),
    }
}

async fn dumped(env: &Env, id: &str, kind: DbKind, db: &str, schema: Option<&str>) -> (Summary, String) {
    let path = env.dir.join(format!("{}.sql", short())).display().to_string();
    let c = open(env, id, (kind == DbKind::Mysql).then_some(db)).await;
    let req = DumpRequest {
        database: db.into(),
        schema: schema.map(Into::into),
        tables: None,
        content: Content::Both,
        path: path.clone(),
        drop_existing: false,
        rows_per_insert: 100,
    };
    let s = dump::run(c.clone(), kind, &req, &Job::quiet()).await.unwrap();
    let _ = c.close().await;
    (s, path)
}

/// Loads the files into a database of their own each, which has a table `victim`; every statement that fails
/// is skipped, as somebody in a hurry would. The table has to be there afterwards.
async fn victim_stays(kind: DbKind, files: &[String], made: &[&str]) {
    for f in files {
        let text = std::fs::read_to_string(f).unwrap();
        own_db(kind, "names_with_line_breaks", async |env, id, _| {
            let t = env.tab(id).await;
            t.ok("CREATE TABLE victim (id int)").await;
            t.ok("INSERT INTO victim VALUES (7)").await;
            let c = open(env, id, None).await;
            let req: SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": f, "skipErrors": true })).unwrap();
            let s = run(c.clone(), kind, &req, &Job::new("win", Arc::new(Quiet(Decision::SkipAll)))).await.unwrap();
            assert_eq!(s.skipped, 0, "{kind:?}: everything in it runs: {:?}\n{text}", s.notes);
            let _ = c.close().await;
            let there = t.rows("SELECT count(*) FROM victim").await;
            assert_eq!(there, [["1"]], "{kind:?}: {text}");
            for m in made {
                assert!(text.contains(m), "{m:?} in {text}");
            }
        })
        .await;
    }
}

/// The connection's name is in the files too.
async fn rename(env: &Env, id: &str, nl: &str) {
    let cfg = env.state.store.get(id).await.unwrap();
    env.state.store.upsert(ConnectionConfig { name: evil("conn", nl), ..cfg }).await.unwrap();
}

async fn all(t: &Tab<'_>, list: &[String]) {
    for s in list {
        t.ok(s).await;
    }
}

#[tokio::test]
async fn postgres() {
    const K: DbKind = DbKind::Postgres;
    for nl in BREAKS {
        own_db(K, "names_with_line_breaks", async |env, id, _| {
            let t = env.tab(id).await;
            rename(env, id, nl).await;
            let n = |w: &str| format!("\"{}\"", evil(w, nl));
            let (sch, table, parent) = (n("s"), n("t"), n("p"));
            let in_schema = |s: &str| {
                vec![
                    format!("CREATE TABLE {s}{parent} (id int PRIMARY KEY)"),
                    format!("CREATE TABLE {s}{table} (id int PRIMARY KEY, {} int, CONSTRAINT {} CHECK (id > 0), CONSTRAINT {} FOREIGN KEY (id) REFERENCES {s}{parent} (id))", n("c"), n("k"), n("f")),
                    format!("INSERT INTO {s}{parent} VALUES (1)"),
                    format!("INSERT INTO {s}{table} VALUES (1, 2)"),
                    format!("COMMENT ON TABLE {s}{table} IS '{}'", evil("c", nl)),
                    format!("CREATE VIEW {s}{} AS SELECT id FROM {s}{table}", n("v")),
                    format!("CREATE MATERIALIZED VIEW {s}{} AS SELECT id FROM {s}{table}", n("m")),
                    format!("CREATE FUNCTION {s}{} () RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$", n("fn")),
                    format!("CREATE TRIGGER {} BEFORE INSERT ON {s}{table} FOR EACH ROW EXECUTE FUNCTION {s}{}()", n("tr"), n("fn")),
                    format!("CREATE SEQUENCE {s}{}", n("q")),
                    format!("CREATE INDEX {} ON {s}{table} (id)", n("i")),
                ]
            };
            t.ok(&format!("CREATE SCHEMA {sch}")).await;
            all(&t, &in_schema(&format!("{sch}."))).await;
            let dump = dumped(env, id, K, &evil("db", nl), Some(&evil("s", nl))).await.1;
            // A whole backup, and one table of it: its parent and its trigger's function are missing.
            let snap = backup_snapshot_now_in(&env.state, id).await.unwrap();
            t.run_backup(&format!("DROP TABLE {sch}.{table} CASCADE"), Choice::Auto).await.unwrap();
            let mut files = vec![dump];
            for e in [snap, env.last(id)] {
                let path = env.dir.join(format!("{}.sql", short())).display().to_string();
                files.extend(backup_export_in(&env.state, id, &e.id, &path).await.unwrap().files);
            }
            victim_stays(K, &files, &[]).await;
        })
        .await;
    }
}

#[tokio::test]
async fn mysql() {
    const K: DbKind = DbKind::Mysql;
    for nl in BREAKS {
        own_db(K, "names_with_line_breaks", async |env, id, db| {
            let t = env.tab(id).await;
            rename(env, id, nl).await;
            let n = |w: &str| format!("`{}`", evil(w, nl));
            let own = format!("{db}{nl}DROP TABLE victim;-- x");
            let fixture = vec![
                format!("CREATE TABLE {} (id int PRIMARY KEY)", n("p")),
                format!("CREATE TABLE {} (id int PRIMARY KEY, {} int COMMENT '{}', CONSTRAINT {} FOREIGN KEY (id) REFERENCES {} (id), CONSTRAINT {} CHECK (id > 0)) COMMENT '{}'", n("t"), n("c"), evil("c", nl), n("f"), n("p"), n("k"), evil("c", nl)),
                format!("INSERT INTO {} VALUES (1)", n("p")),
                format!("INSERT INTO {} VALUES (1, 2)", n("t")),
                format!("CREATE VIEW {} AS SELECT id FROM {}", n("v"), n("t")),
                format!("CREATE PROCEDURE {} () BEGIN SELECT ';; DROP TABLE victim;;'; END", n("pr")),
                format!("CREATE FUNCTION {} () RETURNS int DETERMINISTIC RETURN 1", n("fn")),
                format!("CREATE TRIGGER {} BEFORE INSERT ON {} FOR EACH ROW SET NEW.id = NEW.id", n("tr"), n("t")),
            ];
            all(&t, &fixture).await;
            let snap = backup_snapshot_now_in(&env.state, id).await.unwrap();
            let mut files = vec![dumped(env, id, K, db, None).await.1];
            // The database's own name, in the head of the file.
            t.ok(&format!("CREATE DATABASE `{own}`")).await;
            t.ok(&format!("CREATE TABLE `{own}`.a (id int)")).await;
            files.push(dumped(env, id, K, &own, None).await.1);
            t.ok(&format!("DROP DATABASE `{own}`")).await;
            t.run_backup(&format!("DROP TABLE {}", n("t")), Choice::Auto).await.unwrap();
            for e in [snap, env.last(id)] {
                let path = env.dir.join(format!("{}.sql", short())).display().to_string();
                files.extend(backup_export_in(&env.state, id, &e.id, &path).await.unwrap().files);
            }
            victim_stays(K, &files, &[]).await;
        })
        .await;
    }
}

/// Written in a mode where `\` doesn't escape: the string ends elsewhere than in the database
/// the file is loaded into. Such a definition is in a comment, and the note names it.
#[tokio::test]
async fn mysql_definitions_of_another_mode() {
    const K: DbKind = DbKind::Mysql;
    own_db(K, "mysql_definitions_of_another_mode", async |env, id, db| {
        let t = env.tab(id).await;
        all(&t, &["CREATE TABLE a (id int, t varchar(99))".into(), "SET sql_mode = 'NO_BACKSLASH_ESCAPES'".into()]).await;
        for s in [
            r"CREATE PROCEDURE p1 () SELECT '\', ';; DROP TABLE victim;; -- '",
            "CREATE PROCEDURE p2 () SELECT '\\', '\nDELIMITER ;\nDROP TABLE victim; -- '",
            r"CREATE FUNCTION p3 () RETURNS text DETERMINISTIC RETURN CONCAT('\', '; DROP TABLE victim; -- ')",
            r"CREATE TRIGGER p4 BEFORE INSERT ON a FOR EACH ROW SET NEW.t = CONCAT('\', '$$;; DROP TABLE victim;; -- ')",
            r"CREATE VIEW p5 AS SELECT '\', '; DROP TABLE victim; -- '",
            "CREATE PROCEDURE fine () SELECT 1",
        ] {
            t.ok(s).await;
        }
        let (s, f) = dumped(env, id, K, db, None).await;
        for p in ["p1", "p2", "p3", "p4"] {
            assert!(s.notes.iter().any(|n| n.contains(p)), "{p}: {:?}", s.notes);
        }
        assert!(!s.notes.iter().any(|n| n.contains("fine")), "{:?}", s.notes);
        victim_stays(K, &[f], &["DELIMITER ;;\nCREATE PROCEDURE `fine`"]).await;
    })
    .await;
}

#[tokio::test]
async fn sqlite() {
    const K: DbKind = DbKind::Sqlite;
    for nl in BREAKS {
        own_db(K, "names_with_line_breaks", async |env, id, _| {
            let t = env.tab(id).await;
            rename(env, id, nl).await;
            let n = |w: &str| format!("\"{}\"", evil(w, nl));
            let fixture = vec![
                format!("CREATE TABLE {} (id INTEGER PRIMARY KEY)", n("p")),
                format!("CREATE TABLE {} (id INTEGER PRIMARY KEY AUTOINCREMENT, {} int, CONSTRAINT {} CHECK (id > 0), CONSTRAINT {} FOREIGN KEY (id) REFERENCES {} (id))", n("t"), n("c"), n("k"), n("f"), n("p")),
                format!("INSERT INTO {} VALUES (1)", n("p")),
                format!("INSERT INTO {} VALUES (1, 2)", n("t")),
                format!("CREATE VIEW {} AS SELECT id FROM {}", n("v"), n("t")),
                format!("CREATE INDEX {} ON {} (id)", n("i"), n("t")),
                format!("CREATE TRIGGER {} AFTER INSERT ON {} BEGIN DELETE FROM {} WHERE id < 0; END", n("tr"), n("t"), n("t")),
            ];
            all(&t, &fixture).await;
            let mut files = vec![dumped(env, id, K, "main", None).await.1];
            let snap = backup_snapshot_now_in(&env.state, id).await.unwrap();
            t.ok("PRAGMA foreign_keys = OFF").await;
            t.run_backup(&format!("DROP TABLE {}", n("t")), Choice::Auto).await.unwrap();
            for e in [snap, env.last(id)] {
                let path = env.dir.join(format!("{}.sql", short())).display().to_string();
                files.extend(backup_export_in(&env.state, id, &e.id, &path).await.unwrap().files);
            }
            victim_stays(K, &files, &[]).await;
        })
        .await;
    }
}

/// Anybody can write text into `sqlite_sequence`, where the number of a sequence belongs. (More
/// than one statement stored as a definition: SQLite refuses to open such a file.)
#[tokio::test]
async fn sqlite_sequences_written_by_hand() {
    const K: DbKind = DbKind::Sqlite;
    own_db(K, "sqlite_sequences_written_by_hand", async |env, id, _| {
        let t = env.tab(id).await;
        all(
            &t,
            &[
                "CREATE TABLE a (id INTEGER PRIMARY KEY AUTOINCREMENT, v int)".into(),
                "INSERT INTO a (v) VALUES (1)".into(),
                "UPDATE sqlite_sequence SET seq = '1); DROP TABLE victim; --'".into(),
            ],
        )
        .await;
        let f = dumped(env, id, K, "main", None).await.1;
        victim_stays(K, &[f], &["VALUES ('a', 0)"]).await;
    })
    .await;
}
