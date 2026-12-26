//! 1.15.2: a backup exported as a plain `.sql` file loads into an empty
//! database through "Run SQL File", row for row: child tables that come before their parents,
//! tables that point at each other or at themselves, keys into another schema, PostgreSQL types
//! the backup has no definition of, and parents that aren't in the backup.
//!
//! An export of a whole database whose views, triggers, functions and procedures call its
//! functions loads the same way without a question; statements that do run a function still
//! ask.
//!
//! PostgreSQL: `TEST_PG_URL`; MySQL: `TEST_MYSQL_URL` and `TEST_MYSQL_ROOT_URL`.
//! `DBC_OLD_EXPORT` (a data directory written by 1.15.1, see `tests/…/old_backups`): the same
//! for backups made before this version.
#![allow(clippy::disallowed_methods)]

mod backup_common;

use backup_common::{own_db, short, skipped, Env, Tab};
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::export::Exported;
use db_client_lib::backup::model::Entry;
use db_client_lib::commands::backup::{backup_export_in, backup_snapshot_now_in};
use db_client_lib::drivers::DbKind;
use db_client_lib::error::DbResult;
use db_client_lib::transfer::dump::{self, Content, DumpRequest};
use db_client_lib::transfer::job::{Decision, Job, Quiet, Summary};
use db_client_lib::transfer::sqlfile::{run, SqlFileRequest};

const PG: &[&str] = &[
    "CREATE SCHEMA shop",
    "CREATE TYPE mood AS ENUM ('好', 'bad')",
    "CREATE TYPE shop.\"Size\" AS ENUM ('S', 'L')",
    "CREATE SEQUENCE shared_seq",
    "CREATE TABLE \"z 父表\" (id serial PRIMARY KEY, up int REFERENCES \"z 父表\" (id), name text UNIQUE, m mood, ms mood[])",
    "COMMENT ON TABLE \"z 父表\" IS 'ends a line;\nand goes on; REFERENCES nothing'",
    "CREATE TABLE shop.stock (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, size shop.\"Size\" DEFAULT 'S', n numeric(30, 10))",
    "CREATE TABLE a_child (id int PRIMARY KEY DEFAULT nextval('shared_seq'), p int NOT NULL REFERENCES \"z 父表\" (id) ON DELETE CASCADE, s int REFERENCES shop.stock (id), t text, at timestamptz, twice int GENERATED ALWAYS AS (p * 2) STORED)",
    "CREATE INDEX a_child_t ON a_child (lower(t))",
    "CREATE TABLE m1 (id int PRIMARY KEY, o int)",
    "CREATE TABLE m2 (id int PRIMARY KEY, o int REFERENCES m1 (id))",
    "INSERT INTO m1 VALUES (1, 10), (2, NULL)",
    "INSERT INTO m2 VALUES (10, 1), (11, 2)",
    "ALTER TABLE m1 ADD CONSTRAINT m1_o FOREIGN KEY (o) REFERENCES m2 (id)",
    "INSERT INTO \"z 父表\" (up, name, m, ms) VALUES (NULL, '它''s \\ 😀', '好', '{好,bad}'), (1, NULL, NULL, NULL), (2, E'a\\nb;\\n-- c', 'bad', '{}')",
    "UPDATE \"z 父表\" SET up = 3 WHERE id = 1",
    "INSERT INTO shop.stock (size, n) SELECT 'L', g * 1.0000000001 FROM generate_series(1, 250) g",
    "INSERT INTO a_child (p, s, t, at) SELECT 1 + g % 3, g, 'r' || g, '2024-01-02 03:04:05.678901+08'::timestamptz + g * interval '1 h' FROM generate_series(1, 250) g",
    "CREATE FUNCTION noted() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.t := 'changed'; RETURN NEW; END $$",
    "CREATE TRIGGER t_noted BEFORE INSERT ON a_child FOR EACH ROW EXECUTE FUNCTION noted()",
];
const PG_TABLES: &[&str] = &["\"z 父表\"", "shop.stock", "a_child", "m1", "m2"];
const PG_TYPES: &[&str] = &["CREATE SCHEMA shop", "CREATE TYPE mood AS ENUM ('好', 'bad')", "CREATE TYPE shop.\"Size\" AS ENUM ('S', 'L')"];

const MY: &[&str] = &[
    "CREATE TABLE `z 父表` (id int AUTO_INCREMENT PRIMARY KEY, up int, name varchar(50), m enum('好','bad'), UNIQUE KEY (name), CONSTRAINT up_fk FOREIGN KEY (up) REFERENCES `z 父表` (id))",
    "CREATE TABLE a_child (id int AUTO_INCREMENT PRIMARY KEY, p int NOT NULL COMMENT 'REFERENCES `gone`', t varchar(50), at timestamp(6) NULL, CONSTRAINT p_fk FOREIGN KEY (p) REFERENCES `z 父表` (id) ON DELETE CASCADE)",
    "CREATE TABLE m1 (id int PRIMARY KEY, o int)",
    "CREATE TABLE m2 (id int PRIMARY KEY, o int, CONSTRAINT m2_o FOREIGN KEY (o) REFERENCES m1 (id))",
    "INSERT INTO m1 VALUES (1, 10), (2, NULL)",
    "INSERT INTO m2 VALUES (10, 1), (11, 2)",
    "ALTER TABLE m1 ADD CONSTRAINT m1_o FOREIGN KEY (o) REFERENCES m2 (id)",
    "INSERT INTO `z 父表` VALUES (1, NULL, '它''s \\\\ 😀', '好'), (2, 1, NULL, NULL), (3, 2, 'a\nb;\n-- c', 'bad')",
    "UPDATE `z 父表` SET up = 3 WHERE id = 1",
    "INSERT INTO a_child (p, t, at) WITH RECURSIVE g (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 250) SELECT 1 + n % 3, concat('r', n), '2024-01-02 03:04:05.678901' FROM g",
];
const MY_TABLES: &[&str] = &["`z 父表`", "a_child", "m1", "m2"];

const LITE: &[&str] = &[
    "CREATE TABLE a_child (id INTEGER PRIMARY KEY, p int NOT NULL REFERENCES \"z 父表\" (id) ON DELETE CASCADE, t text)",
    "CREATE TABLE \"z 父表\" (id INTEGER PRIMARY KEY, up int REFERENCES \"z 父表\" (id), name text)",
    "CREATE TABLE m1 (id int PRIMARY KEY, o int REFERENCES m2 (id))",
    "CREATE TABLE m2 (id int PRIMARY KEY, o int REFERENCES m1 (id))",
    "PRAGMA foreign_keys = OFF",
    "INSERT INTO m1 VALUES (1, 10), (2, NULL)",
    "INSERT INTO m2 VALUES (10, 1), (11, 2)",
    "INSERT INTO \"z 父表\" VALUES (1, 3, '它''s \\ 😀'), (2, 1, NULL), (3, 2, 'a\nb;\n-- c')",
    "INSERT INTO a_child (p, t) WITH RECURSIVE g (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 250) SELECT 1 + n % 3, 'r' || n FROM g",
];
const LITE_TABLES: &[&str] = &["\"z 父表\"", "a_child", "m1", "m2"];

fn cases() -> [(DbKind, &'static [&'static str], &'static [&'static str]); 3] {
    [(DbKind::Postgres, PG, PG_TABLES), (DbKind::Mysql, MY, MY_TABLES), (DbKind::Sqlite, LITE, LITE_TABLES)]
}

async fn rows(t: &Tab<'_>, tables: &[&str]) -> Vec<Vec<Vec<String>>> {
    let mut all = Vec::new();
    for n in tables {
        all.push(t.rows(&format!("SELECT * FROM {n} ORDER BY id")).await);
    }
    all
}

/// The foreign keys there are: child and parent.
async fn keys(t: &Tab<'_>, kind: DbKind) -> Vec<Vec<String>> {
    t.rows(match kind {
        DbKind::Postgres => "SELECT conrelid::regclass::text, confrelid::regclass::text, convalidated FROM pg_constraint WHERE contype = 'f' ORDER BY 1, 2",
        DbKind::Mysql => "SELECT TABLE_NAME, REFERENCED_TABLE_NAME FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = DATABASE() ORDER BY 1, 2",
        _ => "SELECT m.name, f.\"table\" FROM sqlite_master m JOIN pragma_foreign_key_list(m.name) f WHERE m.type = 'table' ORDER BY 1, 2",
    })
    .await
}

async fn export(env: &Env, id: &str, e: &Entry) -> (Exported, String) {
    let path = env.dir.join(format!("{}.sql", short()));
    let out = backup_export_in(&env.state, id, &e.id, &path.to_string_lossy()).await.unwrap();
    let text = std::fs::read_to_string(&out.files[0]).unwrap();
    (out, text)
}

/// "Run SQL File", stopping at the first statement that fails.
async fn load(env: &Env, id: &str, kind: DbKind, file: &str) -> DbResult<Summary> {
    let conn = env.state.open_dedicated(id, None).await.unwrap();
    let req: SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": file })).unwrap();
    let r = run(conn.relational().unwrap().clone(), kind, &req, &Job::new("win", std::sync::Arc::new(Quiet(Decision::Abort)))).await;
    let _ = conn.base().close().await;
    r
}

#[tokio::test]
async fn an_exported_backup_loads_into_an_empty_database() {
    for (kind, fixture, tables) in cases() {
        own_db(kind, "an_exported_backup_loads", async |env, id, _| {
            let tab = env.tab(id).await;
            for s in fixture {
                tab.ok(s).await;
            }
            let (then, then_keys) = (rows(&tab, tables).await, keys(&tab, kind).await);
            let e = backup_snapshot_now_in(&env.state, id).await.unwrap();
            let (out, text) = export(env, id, &e).await;
            own_db(kind, "an_exported_backup_loads", async |to, to_id, _| {
                let t = to.tab(to_id).await;
                if kind == DbKind::Postgres {
                    assert!(text.contains("-- mood, shop.\"Size\"\n") || text.contains("-- shop.\"Size\", mood\n"), "{}", &text[..800]);
                    assert!(out.notes.iter().any(|n| n.contains("mood") && n.contains("shop.\"Size\"")), "{:?}", out.notes);
                    assert!(text.contains("-- CREATE TRIGGER t_noted") && out.notes.iter().any(|n| n.contains("触发器")), "{:?}", out.notes);
                    for s in PG_TYPES {
                        t.ok(s).await;
                    }
                } else {
                    assert!(out.notes.is_empty(), "{:?}", out.notes);
                }
                load(to, to_id, kind, &out.files[0]).await.unwrap_or_else(|e| panic!("{kind:?}: {e:?}\n{}", &text[..text.len().min(4000)]));
                assert_eq!(rows(&t, tables).await, then, "{kind:?}");
                assert_eq!(keys(&t, kind).await, then_keys, "{kind:?}");
                // It is in use from here: new rows get new numbers, and the keys hold.
                if kind == DbKind::Postgres {
                    t.ok("INSERT INTO \"z 父表\" (up) VALUES (1)").await;
                    t.ok("INSERT INTO shop.stock (n) VALUES (1)").await;
                }
                let insert = if kind == DbKind::Postgres { "INSERT INTO a_child (id, p) VALUES (1000, 999)" } else { "INSERT INTO a_child (p) VALUES (999)" };
                assert!(t.run_backup(insert, Choice::Skip).await.is_err(), "{kind:?}: the key holds");
            })
            .await;
        })
        .await;
    }
}

/// One table backed up before a change: its parents aren't in the backup. The file still loads,
/// and the keys are at its end, with the tables they need.
#[tokio::test]
async fn parents_that_are_not_in_the_backup() {
    for (kind, fixture, tables) in cases() {
        own_db(kind, "parents_not_in_the_backup", async |env, id, _| {
            let tab = env.tab(id).await;
            for s in fixture {
                tab.ok(s).await;
            }
            let i = tables.iter().position(|t| *t == "a_child").unwrap();
            let then = rows(&tab, &tables[i..=i]).await;
            tab.run_backup("DROP TABLE a_child", Choice::Auto).await.unwrap();
            let (out, text) = export(env, id, &env.last(id)).await;
            own_db(kind, "parents_not_in_the_backup", async |to, to_id, _| {
                load(to, to_id, kind, &out.files[0]).await.unwrap_or_else(|e| panic!("{kind:?}: {e:?}\n{text}"));
                let t = to.tab(to_id).await;
                assert_eq!(rows(&t, &tables[i..=i]).await, then, "{kind:?}");
                let end = text.rsplit_once("');").map(|x| x.1).unwrap_or_default();
                assert!(end.lines().any(|l| l.starts_with("-- ") && l.contains("z 父表")), "{kind:?}: {end}");
                assert!(out.notes.iter().any(|n| n.contains("外键")), "{:?}", out.notes);
                if kind != DbKind::Sqlite {
                    assert!(keys(&t, kind).await.is_empty());
                    // As the comment says: with the parents there, the statements in it run.
                    // (The sequence is there: the file made it.)
                    for s in fixture[..if kind == DbKind::Postgres { 7 } else { 1 }].iter().filter(|s| !s.starts_with("CREATE SEQUENCE")) {
                        t.ok(s).await;
                    }
                    t.ok("DELETE FROM a_child").await;
                    let sql: Vec<&str> = end.lines().filter_map(|l| l.strip_prefix("-- ")).filter(|l| l.starts_with("ALTER TABLE")).collect();
                    assert_eq!(sql.len(), if kind == DbKind::Postgres { 2 } else { 1 }, "{end}");
                    for s in sql {
                        t.ok(s).await;
                    }
                }
            })
            .await;
        })
        .await;
    }
}

/// Partitions load as tables of their own; a key to the partitioned table, whose rows are in
/// them, waits in a comment instead of stopping the file.
#[tokio::test]
async fn keys_to_a_partitioned_table() {
    own_db(DbKind::Postgres, "keys_to_a_partitioned_table", async |env, id, _| {
        let tab = env.tab(id).await;
        for s in [
            "CREATE TABLE p (id int PRIMARY KEY) PARTITION BY RANGE (id)",
            "CREATE TABLE p_1 PARTITION OF p FOR VALUES FROM (0) TO (100)",
            "CREATE TABLE a (id int PRIMARY KEY, r int REFERENCES p (id))",
            "INSERT INTO p VALUES (1), (2)",
            "INSERT INTO a VALUES (1, 1), (2, 2)",
        ] {
            tab.ok(s).await;
        }
        let e = backup_snapshot_now_in(&env.state, id).await.unwrap();
        let (out, text) = export(env, id, &e).await;
        own_db(DbKind::Postgres, "keys_to_a_partitioned_table", async |to, to_id, _| {
            load(to, to_id, DbKind::Postgres, &out.files[0]).await.unwrap_or_else(|e| panic!("{e:?}\n{text}"));
            let t = to.tab(to_id).await;
            assert_eq!(rows(&t, &["a", "p_1"]).await, [[["1", "1"], ["2", "2"]].map(|r| r.map(str::to_owned).to_vec()).to_vec(), [["1"], ["2"]].map(|r| r.map(str::to_owned).to_vec()).to_vec()]);
            assert!(text.contains("-- ALTER TABLE ") && out.notes.len() == 1, "{text}");
        })
        .await;
    })
    .await;
}

/// psql of the docker image `DBC_PSQL_IMAGE` runs `before`, then `file`, in database `db` of
/// `TEST_PG_URL`, stopping at the first error, and says whether row level security is on and
/// forced for `two`. (The connection goes in its environment, not on its command line.)
fn psql(db: &str, file: &str, before: &[&str]) -> Option<std::process::Output> {
    use std::io::Write;
    let image = std::env::var("DBC_PSQL_IMAGE").ok().filter(|i| !i.is_empty())?;
    let url: tokio_postgres::Config = std::env::var("TEST_PG_URL").ok()?.parse().ok()?;
    let host = match url.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(h)) => h.clone(),
        _ => "localhost".into(),
    };
    let mut child = std::process::Command::new("docker")
        .args(["run", "--rm", "-i", "--network", "host", "-e", "PGHOST", "-e", "PGPORT", "-e", "PGUSER", "-e", "PGPASSWORD", "-e", "PGDATABASE"])
        .args([image.as_str(), "psql", "-X", "-q", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-f", "-"])
        .env("PGHOST", host)
        .env("PGPORT", url.get_ports().first().copied().unwrap_or(5432).to_string())
        .env("PGUSER", url.get_user().unwrap_or_default())
        .env("PGPASSWORD", url.get_password().map(|p| String::from_utf8_lossy(p).into_owned()).unwrap_or_default())
        .env("PGDATABASE", db)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let script = format!("{};\n{file}\nSELECT relrowsecurity, relforcerowsecurity FROM pg_class WHERE oid = 'two'::regclass;\n", before.join(";\n"));
    child.stdin.take()?.write_all(script.as_bytes()).ok()?;
    child.wait_with_output().ok()
}

/// What the backup has and the file leaves out is named, in the notes and in
/// comments at the end with its statements. PostgreSQL: row level security is on after the rows
/// (forced, as it was), a disabled trigger is said to have been, both identity columns and the
/// shared sequences go on from where they were, and what the definitions use is named.
#[tokio::test]
async fn what_the_file_leaves_out() {
    const PG_NEEDS: &[&str] = &["CREATE TYPE e1 AS ENUM ('a', 'b')", "CREATE FUNCTION f1(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT $1'"];
    let pg: Vec<&str> = PG_NEEDS.iter().copied().chain([
        "CREATE SCHEMA seqs",
        "CREATE SEQUENCE seqs.n",
        "CREATE SEQUENCE shared",
        "CREATE TABLE two (a int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, b int GENERATED BY DEFAULT AS IDENTITY, x int DEFAULT nextval('seqs.n'), tag text, CHECK (f1(x) >= 0), CHECK (tag::e1 <> 'b'::e1))",
        "CREATE TABLE u1 (id int PRIMARY KEY DEFAULT nextval('shared'), v text)",
        "CREATE TABLE u2 (id int PRIMARY KEY DEFAULT nextval('shared'), v text)",
        "CREATE TABLE u3 (id int PRIMARY KEY DEFAULT nextval('shared'))",
        "CREATE VIEW v1 AS SELECT a, tag FROM two",
        "GRANT SELECT ON u1 TO PUBLIC",
        "INSERT INTO two (tag) SELECT 'a' FROM generate_series(1, 5)",
        "INSERT INTO two (b, tag) VALUES (100, 'a')",
        "INSERT INTO u1 (v) SELECT 'x' FROM generate_series(1, 3)",
        "INSERT INTO u2 (v) SELECT 'y' FROM generate_series(1, 4)",
        "CREATE POLICY p1 ON two USING (true)",
        "ALTER TABLE two ENABLE ROW LEVEL SECURITY",
        "CREATE TRIGGER tr BEFORE UPDATE ON u2 FOR EACH ROW EXECUTE FUNCTION suppress_redundant_updates_trigger()",
        "ALTER TABLE u2 DISABLE TRIGGER tr",
        // Sequences no setval can put back from the rows: the file still runs to its end.
        "CREATE SEQUENCE inv_seq",
        "CREATE SEQUENCE s10",
        "CREATE SEQUENCE st",
        "CREATE SEQUENCE z0",
        "CREATE SEQUENCE dn INCREMENT -1",
        "CREATE TABLE odd (id int PRIMARY KEY, code text DEFAULT 'INV' || lpad(nextval('inv_seq')::text, 6, '0'), n bigint DEFAULT nextval('s10') * 10, t text DEFAULT nextval('st')::text)",
        "INSERT INTO odd (id) VALUES (1), (2)",
        "CREATE TABLE tz (id int DEFAULT nextval('z0'))",
        "INSERT INTO tz VALUES (0)",
        "CREATE TABLE td (id int DEFAULT nextval('dn'))",
        "INSERT INTO td DEFAULT VALUES",
        "INSERT INTO td DEFAULT VALUES",
        "CREATE TABLE ti (a int GENERATED ALWAYS AS IDENTITY, b int GENERATED BY DEFAULT AS IDENTITY)",
        "ALTER SEQUENCE ti_a_seq RENAME TO xa",
        "ALTER SEQUENCE ti_b_seq RENAME TO xb",
        "INSERT INTO ti (b) VALUES (0), (0)",
    ]).collect();
    let my: &[&str] = &[
        "CREATE TABLE c (id int PRIMARY KEY, x int)",
        "INSERT INTO c VALUES (1, 2)",
        "CREATE TRIGGER tr BEFORE INSERT ON c FOR EACH ROW SET NEW.x = 1",
        "CREATE VIEW v AS SELECT id FROM c",
    ];
    let lite: &[&str] = &["CREATE TABLE c (id INTEGER PRIMARY KEY, x int)", "INSERT INTO c VALUES (1, 2)", "CREATE TRIGGER tr AFTER INSERT ON c BEGIN UPDATE c SET x = 1 WHERE id = new.id; END"];
    for (kind, fixture) in [(DbKind::Postgres, pg.as_slice()), (DbKind::Mysql, my), (DbKind::Sqlite, lite)] {
        own_db(kind, "what_the_file_leaves_out", async |env, id, _| {
            let tab = env.tab(id).await;
            for s in fixture {
                tab.ok(s).await;
            }
            if kind == DbKind::Postgres {
                // Forced only now: the backup reads the rows as their owner.
                tab.ok("ALTER TABLE two FORCE ROW LEVEL SECURITY").await;
            }
            let e = backup_snapshot_now_in(&env.state, id).await.unwrap();
            let (out, text) = export(env, id, &e).await;
            let notes = out.notes.join("\n");
            let end = text.rsplit_once("\nINSERT INTO").map(|x| x.1).unwrap_or_default();
            assert!(notes.contains("这些没有写进文件") && end.contains("-- 这些没有写进文件"), "{kind:?}: {notes}\n{end}");
            own_db(kind, "what_the_file_leaves_out", async |to, to_id, _| {
                let t = to.tab(to_id).await;
                match kind {
                    DbKind::Postgres => {
                        for n in ["行级权限策略 \"p1\"", "视图 public.v1", "\"public\".\"u1\" 的权限", "策略补上之前", "f1()", "e1", "步长"] {
                            assert!(notes.contains(n), "{n}: {notes}");
                        }
                        let unset = out.notes.iter().find(|n| n.contains("自己用 setval")).unwrap_or_else(|| panic!("{notes}"));
                        assert!(["inv_seq", "s10", "st"].iter().all(|n| unset.contains(n)), "{unset}");
                        assert!(end.contains("-- CREATE POLICY \"p1\"") && end.contains("-- GRANT SELECT ON TABLE") && end.contains("-- CREATE VIEW \"public\".\"v1\""), "{end}");
                        assert!(text.contains("原来是停用的"), "{text}");
                        for s in PG_NEEDS {
                            t.ok(s).await;
                        }
                    }
                    DbKind::Mysql => assert!(notes.contains("触发器 `tr`") && notes.contains("视图 v") && end.contains("-- CREATE TRIGGER") && end.contains("-- CREATE ") && end.contains("VIEW `v`"), "{notes}\n{end}"),
                    _ => assert!(notes.contains("触发器 \"tr\"") && end.contains("-- CREATE TRIGGER tr AFTER INSERT ON c BEGIN"), "{notes}\n{end}"),
                }
                load(to, to_id, kind, &out.files[0]).await.unwrap_or_else(|e| panic!("{kind:?}: {e:?}\n{text}"));
                if kind != DbKind::Postgres {
                    let none = if kind == DbKind::Mysql {
                        "SELECT count(*) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE()"
                    } else {
                        "SELECT count(*) FROM sqlite_master WHERE type = 'trigger'"
                    };
                    assert_eq!(t.rows(none).await, [["0"]], "{kind:?}: left out, as said");
                    assert_eq!(t.rows("SELECT id, x FROM c").await, [["1", "2"]]);
                    return;
                }
                assert_eq!(t.rows("SELECT relrowsecurity, relforcerowsecurity FROM pg_class WHERE oid = 'two'::regclass").await, [["t", "t"]]);
                assert_eq!(t.rows("SELECT count(*) FROM pg_policies WHERE tablename = 'two'").await, [["0"]]);
                assert_eq!(t.rows("SELECT tgenabled FROM pg_trigger WHERE tgname = 'tr'").await, [["O"]], "enabled once loaded, as the comment says");
                // A new row gets the numbers it would have got there.
                for (db, x) in [(&tab, "source"), (&t, "loaded")] {
                    db.ok("ALTER TABLE two NO FORCE ROW LEVEL SECURITY").await;
                    assert_eq!(db.rows("INSERT INTO two (tag) VALUES ('a') RETURNING a, b, x").await, [["7", "6", "7"]], "{x}");
                    assert_eq!(db.rows("SELECT nextval('shared')").await, [["8"]], "{x}");
                    assert_eq!(db.rows("INSERT INTO ti DEFAULT VALUES RETURNING a").await, [["3"]], "{x}");
                }
                // And through psql, stopping at the first error: it runs to the end, too.
                own_db(kind, "what_the_file_leaves_out", async |_, _, db| {
                    let Some(r) = psql(db, &text, PG_NEEDS) else { return eprintln!("DBC_PSQL_IMAGE not set: psql not tried") };
                    assert!(r.status.success(), "psql: {}", String::from_utf8_lossy(&r.stderr));
                    assert!(String::from_utf8_lossy(&r.stdout).contains("t|t"), "{}", String::from_utf8_lossy(&r.stdout));
                })
                .await;
            })
            .await;
        })
        .await;
    }
}

/// Backups 1.15.1 made of the same fixtures (`DBC_OLD_EXPORT/<kind>`: its data directory, with
/// `then.json`: the connection, the backup and the rows).
#[tokio::test]
#[ignore = "needs DBC_OLD_EXPORT, written by 1.15.1's own code"]
async fn backups_made_by_1_15_1() {
    let root = std::path::PathBuf::from(std::env::var("DBC_OLD_EXPORT").unwrap());
    for (kind, _, tables) in cases() {
        let name = format!("{kind:?}").to_lowercase();
        let from = root.join(&name);
        let then: serde_json::Value = serde_json::from_slice(&std::fs::read(from.join("then.json")).unwrap()).unwrap();
        let (id, entry) = (then["id"].as_str().unwrap().to_owned(), then["entry"].as_str().unwrap().to_owned());
        let old = std::mem::ManuallyDrop::new(Env::at(from));
        let e = old.state.backups.store.find(&id, &entry).unwrap();
        let path = old.dir.join("export.sql");
        let out = backup_export_in(&old.state, &id, &e.id, &path.to_string_lossy()).await.unwrap();
        own_db(kind, "backups_made_by_1_15_1", async |to, to_id, _| {
            let t = to.tab(to_id).await;
            if kind == DbKind::Postgres {
                assert!(out.notes.iter().any(|n| n.contains("mood")), "{:?}", out.notes);
                for s in PG_TYPES {
                    t.ok(s).await;
                }
            }
            load(to, to_id, kind, &out.files[0]).await.unwrap_or_else(|e| panic!("{kind:?}: {e:?}"));
            assert_eq!(serde_json::to_value(rows(&t, tables).await).unwrap(), then["rows"], "{kind:?}");
            assert_eq!(serde_json::to_value(keys(&t, kind).await).unwrap(), then["keys"], "{kind:?}");
            eprintln!("{name}: loaded, {} rows", out.rows);
        })
        .await;
    }
}

/// Writes what [`backups_made_by_1_15_1`] reads (run in a copy of the 1.15.1 tree).
#[tokio::test]
#[ignore = "writes DBC_OLD_EXPORT"]
async fn write_old_backups() {
    let root = std::path::PathBuf::from(std::env::var("DBC_OLD_EXPORT").unwrap());
    for (kind, fixture, tables) in cases() {
        own_db(kind, "write_old_backups", async |env, id, _| {
            let tab = env.tab(id).await;
            for s in fixture {
                tab.ok(s).await;
            }
            let (rows, keys) = (rows(&tab, tables).await, keys(&tab, kind).await);
            let e = backup_snapshot_now_in(&env.state, id).await.unwrap();
            let to = root.join(format!("{kind:?}").to_lowercase());
            let _ = std::fs::remove_dir_all(&to);
            assert!(std::process::Command::new("cp").arg("-Rp").arg(&env.dir).arg(&to).status().unwrap().success());
            std::fs::write(to.join("then.json"), serde_json::json!({ "id": id, "entry": e.id, "rows": rows, "keys": keys }).to_string()).unwrap();
        })
        .await;
    }
    let _ = skipped;
}

/// Records what it is asked (and whether "run it without a backup" was offered) and answers
/// with its decision.
struct Asked(std::sync::Mutex<Vec<String>>, Decision);

impl db_client_lib::transfer::job::Sink for Asked {
    fn progress(&self, _: &db_client_lib::transfer::job::Progress) {}
    fn ask(&self, q: db_client_lib::transfer::job::Question, answer: tokio::sync::oneshot::Sender<Decision>) {
        let offered = if q.without_backup { " [without backup]" } else { "" };
        self.0.lock().unwrap().push(format!("{}: {} ({:?}){offered}", q.statement, q.sql, q.error.code));
        let _ = answer.send(self.1);
    }
}

/// "Run SQL File" as the app runs it: backups before changes on, asking when unsure (and
/// answering "stop").
async fn load_backed_up(env: &Env, id: &str, kind: DbKind, db: &str, file: &str) -> (DbResult<Summary>, Vec<String>) {
    load_answering(env, id, kind, db, file, Decision::Abort).await
}

async fn load_answering(env: &Env, id: &str, kind: DbKind, db: &str, file: &str, answer: Decision) -> (DbResult<Summary>, Vec<String>) {
    use db_client_lib::commands::backup::FileHook;
    let db = (kind != DbKind::Sqlite).then(|| db.to_owned());
    let conn = env.state.open_dedicated(id, db.as_deref()).await.unwrap();
    let rel = conn.relational().unwrap().clone();
    let asked = std::sync::Arc::new(Asked(Default::default(), answer));
    let job = Job::new("s6", asked.clone());
    let hook = FileHook::new(&env.state, env.state.saved(id).await.unwrap(), rel.clone(), db, Choice::Auto, "s6.sql".into(), Some(job.clone()), true, false);
    let req: SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": file })).unwrap();
    let r = db_client_lib::transfer::sqlfile::run_hooked(rel, kind, &req, &job, Some(&hook)).await;
    drop(hook);
    let _ = conn.base().close().await;
    let asked = asked.0.lock().unwrap().clone();
    (r, asked)
}

/// A real mysqldump file (8.4: `/*!40101 SET … */` throughout, two tables pointing at each
/// other with `FOREIGN_KEY_CHECKS=0`, a trigger, a view) loads into an empty database in one go
/// with backups before changes on: nothing asked, nothing skipped.
#[tokio::test]
async fn a_mysqldump_file_loads_with_backups_on() {
    own_db(DbKind::Mysql, "a_mysqldump_file_loads_with_backups_on", async |env, id, db| {
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mysqldump_8_4.sql");
        let (r, asked) = load_backed_up(env, id, DbKind::Mysql, db, &file.to_string_lossy()).await;
        assert_eq!(asked, Vec::<String>::new());
        let s = r.unwrap();
        assert_eq!(s.skipped, 0, "{:?}", s.notes);
        let t = env.tab(id).await;
        assert_eq!(t.rows("SELECT id, b_id, name FROM a ORDER BY id").await, [["1", "2", "甲"], ["2", "1", "it's"]]);
        assert_eq!(t.rows("SELECT id, a_id, note FROM b ORDER BY id").await, [["1", "1", "x;y"], ["2", "2", "/* not */ -- a comment"]]);
        assert_eq!(keys(&t, DbKind::Mysql).await, [["a", "b"], ["b", "a"]]);
        assert_eq!(t.rows("SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE()").await, [["a_ins"]]);
        assert_eq!(t.rows("SELECT count(*) FROM ab").await, [["2"]]);
        t.ok("INSERT INTO b VALUES (3, NULL, 'n')").await;
        t.ok("INSERT INTO a VALUES (3, 3, 'n')").await;
        assert_eq!(t.rows("SELECT what FROM log").await, [["a 3"]]);
    })
    .await;
}

/// A MySQL backup exported here (it starts with `/*!40101 SET NAMES utf8mb4 */`) loads into
/// an empty database through "Run SQL File" with backups before changes on, in one go.
#[tokio::test]
async fn an_exported_mysql_backup_loads_with_backups_on() {
    own_db(DbKind::Mysql, "an_exported_mysql_backup_loads_with_backups_on", async |env, id, _| {
        let tab = env.tab(id).await;
        for s in MY {
            tab.ok(s).await;
        }
        let (then, then_keys) = (rows(&tab, MY_TABLES).await, keys(&tab, DbKind::Mysql).await);
        let e = backup_snapshot_now_in(&env.state, id).await.unwrap();
        let (out, text) = export(env, id, &e).await;
        assert!(text.contains("/*!40101"), "{}", &text[..text.len().min(400)]);
        own_db(DbKind::Mysql, "an_exported_mysql_backup_loads_with_backups_on", async |to, to_id, to_db| {
            let (r, asked) = load_backed_up(to, to_id, DbKind::Mysql, to_db, &out.files[0]).await;
            assert_eq!(asked, Vec::<String>::new());
            let s = r.unwrap();
            assert_eq!(s.skipped, 0, "{:?}", s.notes);
            let t = to.tab(to_id).await;
            assert_eq!(rows(&t, MY_TABLES).await, then);
            assert_eq!(keys(&t, DbKind::Mysql).await, then_keys);
        })
        .await;
    })
    .await;
}

/// A change written inside `/*!…*/` is backed up like any other, typed in the editor or in
/// a SQL file.
#[tokio::test]
async fn a_change_inside_a_versioned_comment_is_backed_up() {
    own_db(DbKind::Mysql, "a_change_inside_a_versioned_comment_is_backed_up", async |env, id, db| {
        let t = env.tab(id).await;
        t.ok("CREATE TABLE v(id int PRIMARY KEY, x int)").await;
        let backed_up = |n: usize| {
            let l = env.state.backups.store.list(id).unwrap();
            assert_eq!(l.len(), n, "{:?}", l.iter().map(|e| &e.tables).collect::<Vec<_>>());
            assert!(l.iter().all(|e| e.tables.iter().any(|t| t.name == "v")));
        };
        for (n, sql) in ["/*!50000 DELETE FROM v WHERE id = 1 */", "/*!50000 UPDATE v SET x = 9 */", "/*M!100000 DELETE FROM v */", "DELETE FROM v /*!50000 WHERE id > 0 */"].iter().enumerate() {
            t.ok("DELETE FROM v").await;
            t.ok("INSERT INTO v VALUES (1, 1), (2, 2)").await;
            t.run_backup(sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
            backed_up(n + 1);
        }
        t.ok("DELETE FROM v").await;
        t.ok("INSERT INTO v VALUES (1, 1), (2, 2)").await;
        let file = env.dir.join("versioned.sql");
        std::fs::write(&file, "/*!40101 SET NAMES utf8mb4 */;\n/*!50000 DELETE FROM v WHERE id = 2 */;\n").unwrap();
        let (r, asked) = load_backed_up(env, id, DbKind::Mysql, db, &file.to_string_lossy()).await;
        assert_eq!(asked, Vec::<String>::new());
        assert_eq!(r.unwrap().skipped, 0);
        backed_up(5);
        assert_eq!(t.rows("SELECT id FROM v").await, [["1"]]);
    })
    .await;
}

/// A statement whose backup can't be worked out asks, and the question can be answered:
/// run it without a backup (it runs, the summary says so), or stop.
#[tokio::test]
async fn a_backup_question_in_a_sql_file_can_be_answered() {
    for kind in [DbKind::Mysql, DbKind::Postgres, DbKind::Sqlite] {
        own_db(kind, "a_backup_question_in_a_sql_file_can_be_answered", async |env, id, db| {
            let t = env.tab(id).await;
            t.ok("CREATE TABLE q(id int PRIMARY KEY)").await;
            t.ok("INSERT INTO q VALUES (1), (2)").await;
            // What it changes can't be told: it calls a function (PostgreSQL), or reads a
            // comment inside an executable one (MySQL), or a view with triggers (SQLite).
            let unsure = match kind {
                DbKind::Mysql => "/*!50000 DELETE /* which? */ FROM q WHERE id = 1 */",
                DbKind::Postgres => {
                    t.ok("CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'DELETE FROM q WHERE id = 1 RETURNING 1'").await;
                    "SELECT f()"
                }
                _ => {
                    t.ok("CREATE VIEW qv AS SELECT * FROM q").await;
                    t.ok("CREATE TRIGGER qv_d INSTEAD OF DELETE ON qv BEGIN DELETE FROM q WHERE id = old.id; END").await;
                    "DELETE FROM qv WHERE id = 1"
                }
            };
            let file = env.dir.join("unsure.sql");
            std::fs::write(&file, format!("{unsure};\nINSERT INTO q VALUES (3);\n")).unwrap();
            let (r, asked) = load_answering(env, id, kind, db, &file.to_string_lossy(), Decision::Abort).await;
            assert_eq!(asked.len(), 1, "{kind:?}: {asked:?}");
            assert!(asked[0].contains("BACKUP_DECISION") && asked[0].ends_with("[without backup]"), "{kind:?}: {asked:?}");
            assert!(r.is_err(), "{kind:?}");
            assert_eq!(t.rows("SELECT id FROM q ORDER BY id").await, [["1"], ["2"]], "{kind:?}: stopped, nothing ran");
            let (r, asked) = load_answering(env, id, kind, db, &file.to_string_lossy(), Decision::NoBackup).await;
            assert_eq!(asked.len(), 1, "{kind:?}: {asked:?}");
            let s = r.unwrap();
            assert_eq!((s.rows, s.skipped), (2, 0), "{kind:?}: {:?}", s.notes);
            assert!(s.notes.iter().any(|n| n.contains("不备份")), "{kind:?}: {:?}", s.notes);
            assert_eq!(t.rows("SELECT id FROM q ORDER BY id").await, [["2"], ["3"]], "{kind:?}");
        })
        .await;
    }
}

/// An exported SQLite backup names the views on its tables (also a
/// view on such a view) and has their statements in comments, as PostgreSQL's and MySQL's do;
/// a view on other tables isn't named. The file still loads, and the views can be made from it.
#[tokio::test]
async fn sqlite_views_are_named_in_the_export() {
    own_db(DbKind::Sqlite, "sqlite_views_are_named_in_the_export", async |env, id, _| {
        let t = env.tab(id).await;
        for s in [
            "CREATE TABLE \"Orders\" (id INTEGER PRIMARY KEY, total int)",
            "CREATE TABLE other (id INTEGER PRIMARY KEY)",
            "INSERT INTO \"Orders\" VALUES (1, 10), (2, 20)",
            "CREATE VIEW big AS SELECT id FROM orders WHERE total > 15",
            "CREATE VIEW \"big ones\" AS SELECT count(*) AS n FROM big",
            "CREATE VIEW unrelated AS SELECT id FROM other",
        ] {
            t.ok(s).await;
        }
        // The backup before a change of "Orders" only.
        t.run_backup("DELETE FROM \"Orders\" WHERE id = 1", Choice::Auto).await.unwrap();
        let e = env.last(id);
        assert_eq!(e.tables.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["Orders"]);
        let (out, text) = export(env, id, &e).await;
        let note = out.notes.iter().find(|n| n.contains("没有写进文件")).unwrap_or_else(|| panic!("{:?}", out.notes));
        assert!(note.contains("视图 big") && note.contains("big ones"), "{note}");
        assert!(!note.contains("unrelated"), "{note}");
        assert!(text.lines().any(|l| l == "-- CREATE VIEW big AS SELECT id FROM orders WHERE total > 15;"), "{text}");
        assert!(text.find("-- CREATE VIEW big AS").unwrap() < text.find("-- CREATE VIEW \"big ones\"").unwrap(), "{text}");
        own_db(DbKind::Sqlite, "sqlite_views_are_named_in_the_export", async |to, to_id, _| {
            load(to, to_id, DbKind::Sqlite, &out.files[0]).await.unwrap();
            let t2 = to.tab(to_id).await;
            for l in text.lines().filter(|l| l.starts_with("-- CREATE VIEW")) {
                t2.ok(l.trim_start_matches("-- ").trim_end_matches(';')).await;
            }
            // (The backup has the row the DELETE took: total 10.)
            assert_eq!(t2.rows("SELECT n FROM \"big ones\"").await, [["0"]]);
            assert_eq!(t2.rows("SELECT total FROM \"Orders\"").await, [["10"]]);
        })
        .await;
        // The views are only named: a restore puts the table back and makes no view (a view
        // that couldn't be made must not hold the table back; older versions read the backup
        // as before).
        for s in ["DROP VIEW \"big ones\"", "DROP VIEW big", "DROP TABLE \"Orders\""] {
            t.ok(s).await;
        }
        env.restore(&env.request(id, &e)).await;
        assert_eq!(t.rows("SELECT total FROM \"Orders\"").await, [["10"]]);
        assert_eq!(t.rows("SELECT count(*) FROM sqlite_master WHERE type = 'view'").await, [["1"]], "only unrelated stays");
    })
    .await;
}

/// A database's export ("Export SQL", structure and data) to a file of the test's own.
async fn dump_of(env: &Env, id: &str, kind: DbKind, db: &str) -> String {
    let conn = env.state.open_dedicated(id, Some(db)).await.unwrap();
    let rel = conn.relational().unwrap().clone();
    let req = DumpRequest {
        database: db.into(),
        schema: (kind == DbKind::Postgres).then(|| "public".into()),
        tables: None,
        content: Content::Both,
        path: env.dir.join(format!("{}.sql", short())).display().to_string(),
        drop_existing: false,
        rows_per_insert: 100,
    };
    dump::run(rel, kind, &req, &Job::quiet()).await.unwrap();
    let _ = conn.base().close().await;
    req.path
}

/// Tables, functions (one calling another), a procedure, views and triggers that call them,
/// bodies of several statements among them.
const MY_DEFINITIONS: &[&str] = &[
    "CREATE TABLE ord (id int PRIMARY KEY, amount int)",
    "INSERT INTO ord VALUES (1, 10), (2, 20)",
    "CREATE TABLE logt (id int AUTO_INCREMENT PRIMARY KEY, ord_id int, v int)",
    "CREATE FUNCTION f_tax(x int) RETURNS int DETERMINISTIC RETURN x * 2",
    "CREATE FUNCTION f_total(x int) RETURNS int DETERMINISTIC BEGIN DECLARE t int; SET t = f_tax(x) + 1; RETURN CASE WHEN t > 0 THEN t ELSE 0 END; END",
    "CREATE PROCEDURE p_log(IN n int) BEGIN DECLARE i int DEFAULT 0; WHILE i < n DO INSERT INTO logt (ord_id, v) VALUES (i, f_tax(i)); SET i = i + 1; END WHILE; \
     IF n > 5 THEN UPDATE ord SET amount = f_total(amount); END IF; END",
    "CREATE VIEW v_ord AS SELECT id, f_total(amount) AS total FROM ord",
    "CREATE TRIGGER ord_ai AFTER INSERT ON ord FOR EACH ROW BEGIN INSERT INTO logt (ord_id, v) VALUES (NEW.id, f_tax(NEW.amount)); END",
    "CREATE TRIGGER ord_bu BEFORE UPDATE ON ord FOR EACH ROW SET NEW.amount = f_tax(NEW.amount)",
];

const PG_DEFINITIONS: &[&str] = &[
    "CREATE TABLE ord (id int PRIMARY KEY, amount int)",
    "INSERT INTO ord VALUES (1, 10), (2, 20)",
    "CREATE TABLE logt (id serial PRIMARY KEY, ord_id int, v int)",
    // (Volatile, as functions are unless declared otherwise.)
    "CREATE FUNCTION f_tax(x int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN x * 2; END $$",
    "CREATE FUNCTION f_total(x int) RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT CASE WHEN f_tax(x) > 0 THEN f_tax(x) + 1 ELSE 0 END; END",
    "CREATE FUNCTION f_total2(x int) RETURNS int LANGUAGE sql AS $$ SELECT f_tax(x) + 2 $$",
    // (A `BEGIN ATOMIC` body that reads a table can't be loaded into an empty database: see
    // the known limits.)
    "CREATE PROCEDURE p_log(n int) LANGUAGE plpgsql AS $$ BEGIN INSERT INTO logt (ord_id, v) VALUES (n, f_tax(n)); UPDATE ord SET amount = f_total(amount) WHERE id = n; END $$",
    "CREATE FUNCTION trg_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO logt (ord_id, v) VALUES (NEW.id, f_tax(NEW.amount)); RETURN NEW; END $$",
    "CREATE VIEW v_ord AS SELECT id, f_total(amount) AS total, f_total2(amount) AS total2 FROM ord",
    "CREATE TRIGGER ord_ai AFTER INSERT ON ord FOR EACH ROW EXECUTE FUNCTION trg_fn()",
];

/// Until 2.0.0 the statement creating a view (trigger, function, procedure) was read as calling
/// the functions its body names, so "Run SQL File" with backups before changes on stopped at it
/// to ask; creating one runs nothing. The export loads into an empty database without a
/// question, and what it made works.
#[tokio::test]
async fn mysql_definitions_calling_functions_load_without_a_question() {
    own_db(DbKind::Mysql, "mysql_definitions_calling_functions", async |env, id, db| {
        let t = env.tab(id).await;
        for s in MY_DEFINITIONS {
            t.ok(s).await;
        }
        let file = dump_of(env, id, DbKind::Mysql, db).await;
        let into = format!("{db}_2");
        let (r, asked) = load_backed_up(env, id, DbKind::Mysql, &into, &file).await;
        assert_eq!(asked, Vec::<String>::new(), "{}", std::fs::read_to_string(&file).unwrap());
        let s = r.unwrap();
        assert_eq!(s.skipped, 0, "{:?}", s.notes);
        let at = |q: &str| q.replace("{in}", &into);
        assert_eq!(
            t.rows(&at("SELECT ROUTINE_TYPE, ROUTINE_NAME FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = '{in}' ORDER BY 1, 2")).await,
            [["FUNCTION", "f_tax"], ["FUNCTION", "f_total"], ["PROCEDURE", "p_log"]]
        );
        assert_eq!(t.rows(&at("SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = '{in}' ORDER BY 1")).await, [["ord_ai"], ["ord_bu"]]);
        assert_eq!(t.rows(&at("SELECT id, total FROM `{in}`.v_ord ORDER BY id")).await, [["1", "21"], ["2", "41"]]);
        t.ok(&at("INSERT INTO `{in}`.ord VALUES (3, 5)")).await;
        t.ok(&at("CALL `{in}`.p_log(2)")).await;
        assert_eq!(t.rows(&at("SELECT ord_id, v FROM `{in}`.logt ORDER BY id")).await, [["3", "10"], ["0", "0"], ["1", "2"]]);
        // Typed in a query tab too.
        for sql in [
            "CREATE OR REPLACE VIEW v_ord AS SELECT id, f_total(amount) AS total FROM ord",
            "CREATE TRIGGER ord_au AFTER UPDATE ON ord FOR EACH ROW INSERT INTO logt (ord_id, v) VALUES (NEW.id, f_tax(NEW.amount))",
        ] {
            t.run_backup(sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e} {:?}", e.data));
        }
    })
    .await;
}

#[tokio::test]
async fn postgres_definitions_calling_functions_load_without_a_question() {
    own_db(DbKind::Postgres, "postgres_definitions_calling_functions", async |env, id, db| {
        let t = env.tab(id).await;
        for s in PG_DEFINITIONS {
            t.ok(s).await;
        }
        let file = dump_of(env, id, DbKind::Postgres, db).await;
        own_db(DbKind::Postgres, "postgres_definitions_calling_functions", async |to, to_id, to_db| {
            let (r, asked) = load_backed_up(to, to_id, DbKind::Postgres, to_db, &file).await;
            assert_eq!(asked, Vec::<String>::new(), "{}", std::fs::read_to_string(&file).unwrap());
            let s = r.unwrap();
            assert_eq!(s.skipped, 0, "{:?}", s.notes);
            let t2 = to.tab(to_id).await;
            assert_eq!(
                t2.rows("SELECT p.prokind::text, p.proname FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = 'public' ORDER BY 2").await,
                [["f", "f_tax"], ["f", "f_total"], ["f", "f_total2"], ["p", "p_log"], ["f", "trg_fn"]]
            );
            assert_eq!(t2.rows("SELECT id, total, total2 FROM v_ord ORDER BY id").await, [["1", "21", "22"], ["2", "41", "42"]]);
            t2.ok("INSERT INTO ord VALUES (3, 5)").await;
            t2.ok("CALL p_log(1)").await;
            assert_eq!(t2.rows("SELECT ord_id, v FROM logt ORDER BY id").await, [["3", "10"], ["1", "2"]]);
            assert_eq!(t2.rows("SELECT amount FROM ord WHERE id = 1").await, [["21"]]);
        })
        .await;
        // Typed in a query tab too.
        for sql in [
            "CREATE OR REPLACE VIEW v_ord AS SELECT id, f_total(amount) AS total, f_total2(amount) AS total2 FROM ord",
            "CREATE OR REPLACE FUNCTION f_total2(x int) RETURNS int LANGUAGE sql AS $$ SELECT f_tax(x) + 2 $$",
            "CREATE OR REPLACE TRIGGER ord_ai AFTER INSERT ON ord FOR EACH ROW EXECUTE FUNCTION trg_fn()",
        ] {
            t.run_backup(sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e} {:?}", e.data));
        }
    })
    .await;
}

/// The statements that do run the function they name still ask, in a query tab and in a SQL
/// file, and say why: the function.
async fn still_asked(kind: DbKind, setup: &[&str], statements: &[&str]) {
    own_db(kind, "statements_running_a_function_still_ask", async |env, id, db| {
        let t = env.tab(id).await;
        for s in setup {
            t.ok(s).await;
        }
        for sql in statements {
            let e = t.run_backup(sql, Choice::Auto).await.err().unwrap_or_else(|| panic!("{kind:?} ran without asking: {sql}"));
            assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{sql}: {e}");
            let why = e.data.as_ref().map(|d| d["backupPlan"]["why"].clone()).unwrap_or_default();
            assert_eq!((why["why"].as_str(), why["name"].as_str()), (Some("function"), Some("f_bump")), "{sql}: {why}");
        }
        // One statement per line of a file (MySQL: the mixed one between DELIMITER lines, as one).
        let mut text = String::new();
        for sql in statements {
            if kind == DbKind::Mysql && sql.contains(';') {
                text.push_str(&format!("DELIMITER $$\n{sql}$$\nDELIMITER ;\n"));
            } else if !sql.contains(';') {
                text.push_str(&format!("{sql};\n"));
            }
        }
        let file = env.dir.join(format!("{}.sql", short()));
        std::fs::write(&file, &text).unwrap();
        let (r, asked) = load_answering(env, id, kind, db, &file.to_string_lossy(), Decision::Skip).await;
        let s = r.unwrap();
        let n = statements.iter().filter(|s| kind == DbKind::Mysql || !s.contains(';')).count();
        assert_eq!(asked.len(), n, "{asked:#?}\n{text}");
        assert!(asked.iter().all(|a| a.ends_with("(Some(\"BACKUP_DECISION\")) [without backup]")), "{asked:#?}");
        assert_eq!(s.skipped as usize, n);
    })
    .await;
}

#[tokio::test]
async fn mysql_statements_running_a_function_still_ask() {
    still_asked(
        DbKind::Mysql,
        &["CREATE TABLE t (id int PRIMARY KEY, n int)", "INSERT INTO t VALUES (1, 1)", "CREATE FUNCTION f_bump(x int) RETURNS int DETERMINISTIC RETURN x + 1"],
        &[
            "CREATE TABLE t2 AS SELECT f_bump(n) AS x FROM t",
            "CREATE EVENT e ON SCHEDULE AT CURRENT_TIMESTAMP + INTERVAL 1 DAY DO UPDATE t SET n = f_bump(n)",
            "CREATE INDEX i ON t ((f_bump(n)))",
            "ALTER TABLE t ADD COLUMN c int DEFAULT (f_bump(1))",
            "SELECT f_bump(n) FROM t",
            "SELECT f_bump(n) INTO @x FROM t",
            "CREATE VIEW v2 AS SELECT 1 AS one; SELECT f_bump(1)",
        ],
    )
    .await;
}

/// A function made and called in one go (one DELIMITER block of a file, the whole text of a
/// query tab): the database doesn't have the function yet when the backup is planned, so the
/// text is read as one that runs, statement by statement, bodies too, and asks. The rows stay.
async fn made_and_called(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    t.ok("CREATE TABLE victim (id int PRIMARY KEY)").await;
    t.ok("INSERT INTO victim VALUES (1), (2), (3)").await;
    let texts = [
        "CREATE FUNCTION fz14() RETURNS int DETERMINISTIC BEGIN DELETE FROM victim; RETURN 1; END; SELECT fz14()",
        "CREATE FUNCTION fn272() RETURNS int DETERMINISTIC lb: BEGIN DECLARE n int; DELETE FROM victim; RETURN 1; END lb; SELECT fn272()",
    ];
    for sql in texts {
        let e = t.run_backup(sql, Choice::Auto).await.err().unwrap_or_else(|| panic!("ran without asking: {sql}"));
        assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{sql}: {e}");
        assert_eq!(t.rows("SELECT count(*) FROM victim").await, [["3"]], "{sql}");
    }
    let text: String = texts.iter().map(|sql| format!("DELIMITER ;;\n{sql} ;;\nDELIMITER ;\n")).collect();
    let file = env.dir.join(format!("{}.sql", short()));
    std::fs::write(&file, &text).unwrap();
    let (r, asked) = load_answering(env, id, DbKind::Mysql, db, &file.to_string_lossy(), Decision::Skip).await;
    let s = r.unwrap();
    assert_eq!(asked.len(), 2, "{asked:#?}\n{text}");
    assert_eq!(s.skipped, 2, "{:?}", s.notes);
    assert_eq!(t.rows("SELECT count(*) FROM victim").await, [["3"]]);
}

#[tokio::test]
async fn mysql_a_function_made_and_called_in_one_go_asks() {
    own_db(DbKind::Mysql, "function_made_and_called", async |env, id, db| made_and_called(env, id, db).await).await;
    backup_common::own_db_on("TEST_MYSQL57_URL", "function_made_and_called", async |env, id, db| made_and_called(env, id, db).await).await;
    backup_common::own_db_on("TEST_MARIADB_URL", "function_made_and_called", async |env, id, db| made_and_called(env, id, db).await).await;
}

/// `begin` named in a DO statement (a parameter): `DO begin OR 1` isn't a block, so the END
/// after it closes the procedure, and the DELETE after that runs (the server stops only at the
/// last END). The text is read as one that runs, statement by statement, and asks, typed in a
/// query tab or in a file's DELIMITER block. The rows stay.
async fn begin_in_a_do_statement(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    t.ok("CREATE TABLE victim (id int PRIMARY KEY)").await;
    t.ok("INSERT INTO victim VALUES (1), (2), (3)").await;
    let texts = [
        "CREATE PROCEDURE pd1(begin INT) BEGIN DO begin OR 1; END; DELETE FROM victim; END",
        "CREATE PROCEDURE pd2(begin INT) BEGIN DECLARE CONTINUE HANDLER FOR 1062 DO begin OR 1; SELECT 1; END; DELETE FROM victim; END",
    ];
    for sql in texts {
        let e = t.run_backup(sql, Choice::Auto).await.err().unwrap_or_else(|| panic!("ran without asking: {sql}"));
        assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{sql}: {e}");
        assert_eq!(t.rows("SELECT count(*) FROM victim").await, [["3"]], "{sql}");
    }
    let text: String = texts.iter().map(|sql| format!("DELIMITER ;;\n{sql} ;;\nDELIMITER ;\n")).collect();
    let file = env.dir.join(format!("{}.sql", short()));
    std::fs::write(&file, &text).unwrap();
    let (r, asked) = load_answering(env, id, DbKind::Mysql, db, &file.to_string_lossy(), Decision::Skip).await;
    let s = r.unwrap();
    assert_eq!(asked.len(), 2, "{asked:#?}\n{text}");
    assert_eq!(s.skipped, 2, "{:?}", s.notes);
    assert_eq!(t.rows("SELECT count(*) FROM victim").await, [["3"]]);
}

#[tokio::test]
async fn mysql_begin_in_a_do_statement_is_read_as_one_that_runs() {
    own_db(DbKind::Mysql, "begin_in_a_do_statement", async |env, id, db| begin_in_a_do_statement(env, id, db).await).await;
    backup_common::own_db_on("TEST_MYSQL57_URL", "begin_in_a_do_statement", async |env, id, db| begin_in_a_do_statement(env, id, db).await).await;
    backup_common::own_db_on("TEST_MARIADB_URL", "begin_in_a_do_statement", async |env, id, db| begin_in_a_do_statement(env, id, db).await).await;
}

#[tokio::test]
async fn postgres_statements_running_a_function_still_ask() {
    still_asked(
        DbKind::Postgres,
        &["CREATE TABLE t (id int PRIMARY KEY, n int)", "INSERT INTO t VALUES (1, 1)", "CREATE FUNCTION f_bump(x int) RETURNS int LANGUAGE sql AS 'SELECT x + 1'"],
        &[
            "CREATE MATERIALIZED VIEW mv AS SELECT f_bump(n) FROM t",
            "CREATE TABLE t2 AS SELECT f_bump(n) AS x FROM t",
            "SELECT f_bump(n) INTO t3 FROM t",
            "CREATE INDEX i ON t ((f_bump(n)))",
            "ALTER TABLE t ADD COLUMN c int DEFAULT f_bump(1)",
            "SELECT f_bump(n) FROM t",
            "CREATE VIEW v2 AS SELECT 1 AS one; SELECT f_bump(1)",
        ],
    )
    .await;
}
