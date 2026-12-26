//! Restoring a backup when what its tables need is gone: the schema (`DROP SCHEMA app
//! CASCADE`), the database (MySQL / MariaDB `DROP DATABASE`; on PostgreSQL dropped from another
//! connection), a type a column uses (an enum after `DROP TYPE … CASCADE`, an extension's type
//! after `DROP EXTENSION … CASCADE`, a view's row type), a type whose fields changed since (`ALTER TYPE … DROP ATTRIBUTE` of the last field or one in the
//! middle, an enum value renamed), the type a table is built from (`CREATE TABLE … OF t`), a function a generated column computes with.
//! The restore can't be done; it says what is missing, what to do first and that nothing was
//! changed, with the server's own words, in the preview and in the restore, over the tables
//! and as new tables (the query tab's undo restores the same way). A preview that can't be read
//! (the database is gone) says to click Try Again next to it once that is done, not to restore
//! again: the backup page's Restore button waits for a preview. Nothing is changed:
//! compared by value. Once what was missing is made again, the restore brings every value
//! back.
//!
//! Needs `TEST_PG_URL` (an account that may create databases and trusted extensions); MySQL /
//! MariaDB: `TEST_MYSQL84_URL`, `TEST_MARIADB_URL` (as root).

mod backup_common;

use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::model::Entry;
use db_client_lib::backup::restore::Request;
use db_client_lib::commands::backup::{backup_preview_in, backup_restore_in};
use db_client_lib::drivers::DbKind;
use db_client_lib::error::DbError;

const CODE: &str = "BACKUP_MISSING_FIRST";

/// The error says what is missing (`name`, when the server's words give one) and keeps the
/// server's words (`server`), in the message and as the detail.
fn says(e: &DbError, name: Option<&str>, server: &str) {
    assert_eq!(e.code.as_deref(), Some(CODE), "{e} {:?}", e.code);
    assert!(e.message.contains(server) && e.detail.as_deref().is_some_and(|d| d.contains(server)), "{e} {:?}", e.detail);
    if let Some(n) = name {
        let before = e.message.split(server).next().unwrap_or_default();
        assert!(before.contains(n), "{e}");
    }
}

fn request(env: &Env, id: &str, e: &Entry, as_new: bool) -> Request {
    Request { as_new, ..env.request(id, e) }
}

/// Restoring `e` over the tables and as new tables fails, saying so. `preview`: the preview
/// fails too (it opens the database), else it is fine (it doesn't use what is missing).
async fn refused(env: &Env, id: &str, e: &Entry, preview: bool, name: Option<&str>, server: &str) {
    let before = env.list(id).len();
    for as_new in [false, true] {
        let req = request(env, id, e, as_new);
        match backup_preview_in(&env.state, &req).await {
            Ok(_) => assert!(!preview, "the preview, as new: {as_new}"),
            Err(err) => {
                assert!(preview, "the preview, as new: {as_new}: {err}");
                says(&err, name, server);
                assert!(err.message.starts_with("读不出恢复预览：") && err.message.contains("然后点“再试一次”"), "{err}");
            }
        }
        let err = backup_restore_in(&env.state, &req).await.map(drop).expect_err("the restore");
        says(&err, name, server);
        assert!(err.message.starts_with("没有恢复，什么都没改：") && err.message.contains("然后再恢复一次"), "{err}");
    }
    // Nothing was changed: no backup was added ("before restore"), no new table left.
    assert_eq!(env.list(id).len(), before);
}

/// The rows of `table`, as JSON, in key order.
async fn rows(t: &Tab<'_>, table: &str, key: &str) -> String {
    t.rows(&format!("SELECT coalesce(string_agg(row_to_json(whole_row)::text, ',' ORDER BY {key}), '') FROM {table} whole_row")).await[0][0].clone()
}

async fn restored_tables(t: &Tab<'_>) -> String {
    t.rows("SELECT count(*) FROM pg_class WHERE relname LIKE '%\\_restored\\_%'").await[0][0].clone()
}

#[tokio::test]
async fn a_missing_schema_type_or_function_is_said_and_nothing_changes() {
    own_db(DbKind::Postgres, "a_missing_schema_type_or_function_is_said_and_nothing_changes", async |env, id, _db| {
        let t = env.tab(id).await;
        // The schema.
        for sql in ["CREATE SCHEMA app", "CREATE TABLE app.orders (id int PRIMARY KEY, v text)", "INSERT INTO app.orders VALUES (1, 'one'), (2, 'two')"] {
            t.ok(sql).await;
        }
        let was = rows(&t, "app.orders", "id").await;
        t.run_backup("DROP SCHEMA app CASCADE", Choice::Auto).await.unwrap();
        let e = env.last(id);
        refused(env, id, &e, false, Some("app"), "schema \"app\" does not exist").await;
        assert_eq!(t.rows("SELECT count(*) FROM pg_namespace WHERE nspname = 'app'").await[0][0], "0");
        assert_eq!(restored_tables(&t).await, "0");
        t.ok("CREATE SCHEMA app").await;
        env.restore(&env.request(id, &e)).await;
        assert_eq!(rows(&t, "app.orders", "id").await, was);

        // An enum.
        for sql in ["CREATE TYPE mood AS ENUM ('sad', 'ok')", "CREATE TABLE feel (id int PRIMARY KEY, m mood)", "INSERT INTO feel VALUES (1, 'sad'), (2, 'ok'), (3, NULL)"] {
            t.ok(sql).await;
        }
        let was = rows(&t, "feel", "id").await;
        t.run_backup("DROP TYPE mood CASCADE", Choice::Auto).await.unwrap();
        let e = env.last(id);
        let now = rows(&t, "feel", "id").await;
        refused(env, id, &e, false, Some("mood"), "type \"mood\" does not exist").await;
        assert_eq!(rows(&t, "feel", "id").await, now);
        assert_eq!(restored_tables(&t).await, "0");
        t.ok("CREATE TYPE mood AS ENUM ('sad', 'ok')").await;
        env.restore(&env.request(id, &e)).await;
        assert_eq!(rows(&t, "feel", "id").await, was);

        // An extension's type.
        for sql in ["CREATE EXTENSION IF NOT EXISTS hstore", "CREATE TABLE attrs (id int PRIMARY KEY, h hstore)", "INSERT INTO attrs VALUES (1, 'a=>1, b=>2')"] {
            t.ok(sql).await;
        }
        let was = rows(&t, "attrs", "id").await;
        t.run_backup("DROP EXTENSION hstore CASCADE", Choice::Auto).await.unwrap();
        let e = env.last(id);
        let now = rows(&t, "attrs", "id").await;
        refused(env, id, &e, false, Some("hstore"), "type \"hstore\" does not exist").await;
        assert_eq!(rows(&t, "attrs", "id").await, now);
        t.ok("CREATE EXTENSION hstore").await;
        env.restore(&env.request(id, &e)).await;
        assert_eq!(rows(&t, "attrs", "id").await, was);

        // A table built from a type: restored over itself it can't take the old columns; as a
        // new table it is a table of its own, so that works.
        for sql in ["CREATE TYPE tyt AS (a int, b int)", "CREATE TABLE typed OF tyt (PRIMARY KEY (a))", "INSERT INTO typed VALUES (1, 2), (3, NULL)"] {
            t.ok(sql).await;
        }
        let was = rows(&t, "typed", "a").await;
        t.run_backup("ALTER TYPE tyt DROP ATTRIBUTE b CASCADE", Choice::Auto).await.unwrap();
        let e = env.last(id);
        let now = rows(&t, "typed", "a").await;
        let n = env.list(id).len();
        assert!(backup_preview_in(&env.state, &request(env, id, &e, false)).await.is_ok());
        let err = backup_restore_in(&env.state, &request(env, id, &e, false)).await.map(drop).expect_err("the restore");
        says(&err, None, "cannot add column to typed table");
        assert_eq!((env.list(id).len(), rows(&t, "typed", "a").await), (n, now));
        t.ok("ALTER TYPE tyt ADD ATTRIBUTE b int CASCADE").await;
        env.restore(&env.request(id, &e)).await;
        assert_eq!(rows(&t, "typed", "a").await, was);

        // A function a generated column computes with.
        let twice = "CREATE FUNCTION twice(x int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT x * 2'";
        for sql in [twice, "CREATE TABLE gen (id int PRIMARY KEY, x int, y int GENERATED ALWAYS AS (twice(x)) STORED)", "INSERT INTO gen (id, x) VALUES (1, 5), (2, NULL)"] {
            t.ok(sql).await;
        }
        let was = rows(&t, "gen", "id").await;
        t.run_backup("DROP FUNCTION twice CASCADE", Choice::Auto).await.unwrap();
        let e = env.last(id);
        let now = rows(&t, "gen", "id").await;
        refused(env, id, &e, false, Some("twice(integer)"), "function twice(integer) does not exist").await;
        assert_eq!(rows(&t, "gen", "id").await, now);
        assert_eq!(restored_tables(&t).await, "0");
        t.ok(twice).await;
        env.restore(&env.request(id, &e)).await;
        assert_eq!(rows(&t, "gen", "id").await, was);

        // A view's row type: the view is made again at the end of the restore, too late for the
        // table whose column has its type; the other tables first, then that one.
        for sql in [
            "CREATE TABLE r (id int PRIMARY KEY, v text)",
            "INSERT INTO r VALUES (1, 'r1'), (2, 'r2')",
            "CREATE VIEW rv AS SELECT id, v FROM r",
            "CREATE TABLE vholder (id int PRIMARY KEY, x rv)",
            "INSERT INTO vholder VALUES (1, ROW(1, 'r1')), (2, NULL)",
        ] {
            t.ok(sql).await;
        }
        let (was_r, was_v) = (rows(&t, "r", "id").await, rows(&t, "vholder", "id").await);
        t.run_backup("DROP TABLE r CASCADE", Choice::Auto).await.unwrap();
        let e = env.last(id);
        let now = rows(&t, "vholder", "id").await;
        refused(env, id, &e, false, Some("rv"), "type \"rv\" does not exist").await;
        assert_eq!(rows(&t, "vholder", "id").await, now);
        assert_eq!(t.rows("SELECT count(*) FROM pg_class WHERE relname IN ('r', 'rv')").await[0][0], "0");
        let all: Vec<String> = env.preview(&env.request(id, &e)).await.tables.iter().map(|p| p.id.clone()).collect();
        let first: Vec<String> = all.iter().filter(|n| !n.ends_with("vholder")).cloned().collect();
        let then: Vec<String> = all.iter().filter(|n| n.ends_with("vholder")).cloned().collect();
        env.restore(&Request { tables: first, ..env.request(id, &e) }).await;
        env.restore(&Request { tables: then, ..env.request(id, &e) }).await;
        assert_eq!((rows(&t, "r", "id").await, rows(&t, "vholder", "id").await), (was_r, was_v));
    })
    .await;
}

/// A type whose fields or values changed since the backup: the error says how to put each kind
/// back, and done so, the restore brings every value back.
#[tokio::test]
async fn a_changed_type_is_said_with_how_to_put_it_back() {
    own_db(DbKind::Postgres, "a_changed_type_is_said_with_how_to_put_it_back", async |env, id, _db| {
        let t = env.tab(id).await;
        // A type's fields changed.
        for sql in ["CREATE TYPE cpx AS (a int, b int)", "CREATE TABLE hold (id int PRIMARY KEY, c cpx)", "INSERT INTO hold VALUES (1, ROW(3, 4)), (2, NULL)"] {
            t.ok(sql).await;
        }
        let was = rows(&t, "hold", "id").await;
        t.run_backup("ALTER TYPE cpx DROP ATTRIBUTE b CASCADE", Choice::Auto).await.unwrap();
        let e = env.last(id);
        let now = rows(&t, "hold", "id").await;
        refused(env, id, &e, false, None, "malformed record literal").await;
        assert_eq!(rows(&t, "hold", "id").await, now);
        assert_eq!(restored_tables(&t).await, "0");
        // The field was the last one: added back, as the error says, it is in its place again.
        let err = backup_restore_in(&env.state, &request(env, id, &e, false)).await.map(drop).expect_err("the restore");
        assert!(err.message.contains("ADD ATTRIBUTE"), "{err}");
        t.ok("ALTER TYPE cpx ADD ATTRIBUTE b int CASCADE").await;
        env.restore(&env.request(id, &e)).await;
        assert_eq!(rows(&t, "hold", "id").await, was);

        // A field gone from the middle: added back it comes last, and the old values still don't
        // go in. Made again with the fields in their old order, the type takes them. That drops
        // every column of the type: the tables of the backup get theirs back with the restore; a
        // table made after the backup (`later`) loses its column, backed up just before.
        for sql in [
            "CREATE TYPE mid AS (a int, b text, c int)",
            "CREATE TABLE hold_mid (id int PRIMARY KEY, m mid, keep text)",
            "INSERT INTO hold_mid VALUES (1, ROW(1, 'one', 3), 'k1'), (2, NULL, 'k2'), (3, ROW(NULL, 'three', NULL), 'k3')",
        ] {
            t.ok(sql).await;
        }
        let values = "SELECT id, m::text, (m).a, (m).b, (m).c, keep FROM hold_mid ORDER BY id";
        let was = t.rows(values).await;
        t.run_backup("ALTER TYPE mid DROP ATTRIBUTE b CASCADE", Choice::Auto).await.unwrap();
        let e = env.last(id);
        for sql in ["CREATE TABLE later (id int PRIMARY KEY, m mid)", "INSERT INTO later VALUES (1, ROW(7, 9))"] {
            t.ok(sql).await;
        }
        let err = backup_restore_in(&env.state, &request(env, id, &e, false)).await.map(drop).expect_err("the restore");
        says(&err, None, "invalid input syntax for type integer");
        for step in ["ADD ATTRIBUTE", "不在最后", "DROP TYPE … CASCADE", "CREATE TYPE", "这份备份里的表"] {
            assert!(err.message.contains(step), "{step}: {err}");
        }
        t.ok("ALTER TYPE mid ADD ATTRIBUTE b text CASCADE").await;
        refused(env, id, &e, false, None, "invalid input syntax for type integer").await;
        t.run_backup("DROP TYPE mid CASCADE", Choice::Auto).await.unwrap();
        let dropped = env.last(id);
        let mut held: Vec<String> = dropped.tables.iter().map(|x| x.name.clone()).collect();
        held.sort();
        assert_eq!(held, ["hold_mid", "later"], "both lose their column, both backed up first");
        let columns = |table: &'static str| format!("SELECT string_agg(column_name, ',' ORDER BY ordinal_position) FROM information_schema.columns WHERE table_name = '{table}' AND table_schema = current_schema()");
        assert_eq!(t.rows(&columns("later")).await, [["id"]]);
        t.ok("CREATE TYPE mid AS (a int, b text, c int)").await;
        env.restore(&env.request(id, &e)).await;
        assert_eq!(t.rows(values).await, was);
        // Only the tables of this backup get the column back.
        assert_eq!(t.rows(&columns("later")).await, [["id"]]);

        // An enum value renamed since: renamed back, the rows go in again.
        for sql in ["CREATE TYPE tone AS ENUM ('calm', 'busy')", "CREATE TABLE toned (id int PRIMARY KEY, t tone)", "INSERT INTO toned VALUES (1, 'calm'), (2, 'busy'), (3, NULL)"] {
            t.ok(sql).await;
        }
        let was = rows(&t, "toned", "id").await;
        t.run_backup("DELETE FROM toned", Choice::Auto).await.unwrap();
        let e = env.last(id);
        t.ok("ALTER TYPE tone RENAME VALUE 'calm' TO 'quiet'").await;
        refused(env, id, &e, false, None, "invalid input value for enum tone").await;
        assert_eq!(rows(&t, "toned", "id").await, "");
        let err = backup_restore_in(&env.state, &request(env, id, &e, false)).await.map(drop).expect_err("the restore");
        assert!(err.message.contains("RENAME VALUE"), "{err}");
        t.ok("ALTER TYPE tone RENAME VALUE 'quiet' TO 'calm'").await;
        env.restore(&env.request(id, &e)).await;
        assert_eq!(rows(&t, "toned", "id").await, was);

    })
    .await;
}

/// MySQL / MariaDB `DROP DATABASE shop`: the restore opens shop, which isn't there.
async fn dropped_database(var: &str, name: &str) {
    own_db_on(var, name, async |env, id, db| {
        let t = env.tab(id).await;
        let shop = format!("{db}_shop");
        for sql in [format!("CREATE DATABASE `{shop}`"), format!("CREATE TABLE `{shop}`.orders (id int PRIMARY KEY, v text)"), format!("INSERT INTO `{shop}`.orders VALUES (1, 'one'), (2, NULL)")] {
            t.ok(&sql).await;
        }
        let read = format!("SELECT coalesce(group_concat(concat(id, ':', coalesce(v, 'null')) ORDER BY id), '') FROM `{shop}`.orders");
        let was = t.rows(&read).await;
        t.run_backup(&format!("DROP DATABASE `{shop}`"), Choice::Auto).await.unwrap();
        let e = env.last(id);
        refused(env, id, &e, true, Some(&shop), &format!("Unknown database '{shop}'")).await;
        let there = format!("SELECT count(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = '{shop}'");
        assert_eq!(t.rows(&there).await[0][0], "0");
        t.ok(&format!("CREATE DATABASE `{shop}`")).await;
        env.restore(&env.request(id, &e)).await;
        assert_eq!(t.rows(&read).await, was);
        t.ok(&format!("DROP DATABASE `{shop}`")).await;
    })
    .await;
}

#[tokio::test]
async fn a_dropped_database_is_said_mysql_84() {
    dropped_database("TEST_MYSQL84_URL", "missing_db_84").await;
}

#[tokio::test]
async fn a_dropped_database_is_said_mariadb() {
    dropped_database("TEST_MARIADB_URL", "missing_db_mdb").await;
}

/// PostgreSQL: the connection's own database dropped from another connection (`DROP DATABASE`
/// can't drop the open one) after a backup of its rows; the preview and the restore open it.
#[tokio::test]
async fn a_dropped_database_is_said_postgres() {
    own_db(DbKind::Postgres, "a_dropped_database_is_said_postgres", async |env, id, db| {
        let Some((cfg, pw)) = pg_from_env() else { return };
        let other = env.tab(&env.add(cfg, pw).await).await;
        let t = env.tab(id).await;
        for sql in ["CREATE TABLE orders (id int PRIMARY KEY, v text)", "INSERT INTO orders VALUES (1, 'one'), (2, NULL)"] {
            t.ok(sql).await;
        }
        let was = rows(&t, "orders", "id").await;
        t.run_backup("DELETE FROM orders", Choice::Auto).await.unwrap();
        let e = env.last(id);
        other.ok(&format!("DROP DATABASE {db} WITH (FORCE)")).await;
        refused(env, id, &e, true, Some(db), &format!("database \"{db}\" does not exist")).await;
        other.ok(&format!("CREATE DATABASE {db}")).await;
        // Made empty again: the table comes back with its rows.
        env.restore(&env.request(id, &e)).await;
        assert_eq!(rows(&env.tab(id).await, "orders", "id").await, was);
    })
    .await;
}
