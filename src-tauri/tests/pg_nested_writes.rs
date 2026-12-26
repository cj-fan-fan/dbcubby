//! PostgreSQL statements that change rows from inside another statement, and `ALTER TYPE`
//! changes that reach the tables using the type:
//!
//! - `CREATE TABLE x AS WITH d AS (DELETE … RETURNING *) SELECT …` (also with `EXPLAIN ANALYZE`
//!   or `CREATE TEMP TABLE` in front), `COPY (DELETE …) TO …`, a CTE whose body has CTEs of its
//!   own, and the whole statement in parentheses are backed up first like
//!   `WITH d AS (DELETE …) SELECT …`; `CREATE TABLE … AS EXECUTE p` is asked about.
//! - `ALTER TYPE x DROP ATTRIBUTE b` (and `ALTER ATTRIBUTE b TYPE … CASCADE`) backs up the
//!   tables with a column of type x, of an array of it, of a composite type holding it (one or
//!   two levels down), and the tables made `OF x`.
//! - `DROP TYPE x CASCADE` finds the tables through composite types that hold x, too.
//!
//! Definitions (`CREATE RULE … DO DELETE …`, function bodies) and plain reads are nothing to
//! back up, as before. Needs `TEST_PG_URL`.

mod backup_common;

use backup_common::*;
use db_client_lib::backup::before::{Choice, Mode};
use db_client_lib::drivers::DbKind;
use serde_json::json;

async fn fresh(t: &Tab<'_>) {
    for sql in [
        "DROP TABLE IF EXISTS arch, arch2, arch4, victim, other CASCADE",
        "CREATE TABLE victim (id int PRIMARY KEY, v text)",
        "INSERT INTO victim VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        "CREATE TABLE other (id int)",
    ] {
        t.ok(sql).await;
    }
}

const ROWS: [[&str; 2]; 3] = [["1", "a"], ["2", "b"], ["3", "c"]];

async fn victim(t: &Tab<'_>) -> Vec<Vec<String>> {
    t.rows("SELECT id, v FROM victim ORDER BY id").await
}

/// Restores the whole backup as the interface does, with the number of rows the preview says
/// go (a table rebuilt from the backup replaces the one there).
async fn restore(env: &Env, id: &str, e: &db_client_lib::backup::model::Entry) {
    let req = env.request(id, e);
    let n = db_client_lib::backup::restore::rows_to_delete(&env.preview(&req).await);
    env.restore(&db_client_lib::backup::restore::Request { confirm_rows: Some(n), ..req }).await;
}

/// The tables the plan of `sql` backs up with their data.
async fn planned(env: &Env, t: &Tab<'_>, sql: &str) -> (Mode, Vec<String>) {
    let p = env.plan(t, &[sql.to_owned()]).await;
    (p[0].mode, p[0].tables.iter().filter(|x| !x.structure_only).map(|x| x.name.clone()).collect())
}

#[tokio::test]
async fn writes_inside_other_statements_are_backed_up() {
    own_db(DbKind::Postgres, "pg_nested_writes", async |env, id, _| {
        let t = env.tab(id).await;
        // Run: backed up first, and the backup restores the rows.
        for sql in [
            "CREATE TABLE arch AS WITH d AS (DELETE FROM victim RETURNING *) SELECT * FROM d",
            "EXPLAIN ANALYZE CREATE TABLE arch2 AS WITH d AS (DELETE FROM victim RETURNING *) SELECT * FROM d",
            "CREATE TEMP TABLE arch3 AS WITH d AS (DELETE FROM victim RETURNING *) SELECT * FROM d",
            "WITH a AS (WITH b AS (SELECT 1) DELETE FROM victim RETURNING *) SELECT * FROM a",
            "(WITH d AS (DELETE FROM victim RETURNING *) SELECT * FROM d)",
        ] {
            fresh(&t).await;
            t.ok("DROP TABLE IF EXISTS pg_temp.arch3").await;
            let (mode, tables) = planned(env, &t, sql).await;
            assert_ne!(mode, Mode::None, "{sql}");
            assert_eq!(tables, ["victim"], "{sql}");
            let before = env.list(id).len();
            t.run_backup(sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e} {:?}", e.data));
            assert_eq!(env.list(id).len(), before + 1, "{sql}: one backup");
            assert_eq!(t.rows("SELECT count(*) FROM victim").await, [["0"]], "{sql}: ran");
            let e = env.last(id);
            restore(env, id, &e).await;
            assert_eq!(victim(&t).await, ROWS, "{sql}: restored");
        }
        // COPY runs its query; its plan backs the table up (where the rows go is another matter).
        fresh(&t).await;
        for sql in ["COPY (DELETE FROM victim RETURNING *) TO STDOUT", "COPY (WITH d AS (DELETE FROM victim RETURNING *) SELECT * FROM d) TO STDOUT WITH (FORMAT csv)"] {
            let (mode, tables) = planned(env, &t, sql).await;
            assert_ne!(mode, Mode::None, "{sql}");
            assert_eq!(tables, ["victim"], "{sql}");
        }
        // A prepared statement run by CREATE TABLE … AS: asked about, nothing runs until answered.
        t.ok("PREPARE pdel AS DELETE FROM victim RETURNING *").await;
        let e = t.run_backup("CREATE TABLE arch4 AS EXECUTE pdel", Choice::Auto).await.unwrap_err();
        assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{e:?}");
        assert_eq!(e.data.as_ref().unwrap()["backupPlan"]["why"], json!({ "why": "program", "keyword": "execute" }));
        assert_eq!(victim(&t).await, ROWS);
        t.ok("DEALLOCATE pdel").await;
        // Definitions and reads: nothing to back up, nothing asked.
        let before = env.list(id).len();
        for sql in [
            "CREATE RULE r_other AS ON INSERT TO other DO ALSO DELETE FROM victim",
            "CREATE FUNCTION f_del() RETURNS void LANGUAGE sql AS $$ DELETE FROM victim $$",
            "CREATE FUNCTION g_del() RETURNS void LANGUAGE plpgsql AS $$ BEGIN DELETE FROM victim; END $$",
            "CREATE TABLE arch AS SELECT * FROM victim",
            "COPY (SELECT * FROM victim) TO STDOUT",
            "WITH d AS (SELECT 1) SELECT * FROM d",
            "BEGIN ISOLATION LEVEL SERIALIZABLE",
            "ROLLBACK",
            "BEGIN READ ONLY",
            "ROLLBACK",
            "BEGIN TRANSACTION",
            "ROLLBACK",
        ] {
            assert_eq!(planned(env, &t, sql).await.0, Mode::None, "{sql}");
            if !sql.starts_with("COPY") {
                t.run_backup(sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
        }
        assert_eq!(env.list(id).len(), before, "no backup");
        assert_eq!(victim(&t).await, ROWS, "definitions only");
        for sql in ["DROP RULE r_other ON other", "DROP FUNCTION f_del()", "DROP FUNCTION g_del()"] {
            t.ok(sql).await;
        }
    })
    .await;
}

/// Types for `ALTER TYPE`: `pv` used as a column type, in an array, inside a composite type one
/// and two levels down; `pt` also with a table made `OF pt`.
async fn types(t: &Tab<'_>) {
    for sql in [
        "DROP TABLE IF EXISTS uses_pv, uses_outer1, uses_outer2, uses_pt, typed_pt CASCADE",
        "DROP TYPE IF EXISTS outer2, outer1, pv, pt CASCADE",
        "CREATE TYPE pv AS (a int, b numeric)",
        "CREATE TYPE outer1 AS (inner_v pv, note text)",
        "CREATE TYPE outer2 AS (o outer1)",
        "CREATE TABLE uses_pv (id int PRIMARY KEY, x pv, xs pv[])",
        "INSERT INTO uses_pv VALUES (1, ROW(1, 2.5), ARRAY[ROW(2, 3.5)::pv])",
        "CREATE TABLE uses_outer1 (id int PRIMARY KEY, o outer1)",
        "INSERT INTO uses_outer1 VALUES (1, ROW(ROW(4, 4.5), 'n'))",
        "CREATE TABLE uses_outer2 (id int PRIMARY KEY, o outer2)",
        "INSERT INTO uses_outer2 VALUES (1, ROW(ROW(ROW(6, 6.5), 'm')))",
        "CREATE TYPE pt AS (a int, b numeric)",
        "CREATE TABLE uses_pt (id int PRIMARY KEY, x pt)",
        "INSERT INTO uses_pt VALUES (1, ROW(1, 2.7))",
        "CREATE TABLE typed_pt OF pt",
        "INSERT INTO typed_pt VALUES (5, 2.7)",
    ] {
        t.ok(sql).await;
    }
}

#[tokio::test]
async fn alter_type_backs_up_the_tables_using_it() {
    own_db(DbKind::Postgres, "pg_alter_type", async |env, id, _| {
        let t = env.tab(id).await;
        types(&t).await;
        let sorted = |sql: &str| {
            let (env, t) = (env, &t);
            let sql = sql.to_owned();
            async move {
                let (mode, mut tables) = planned(env, t, &sql).await;
                tables.sort();
                (mode, tables)
            }
        };
        // Without CASCADE the field goes from every column using pv, however deep.
        assert_eq!(sorted("ALTER TYPE pv DROP ATTRIBUTE b").await, (Mode::Tables, vec!["uses_outer1".into(), "uses_outer2".into(), "uses_pv".into()]));
        assert_eq!(sorted("ALTER TYPE pt DROP ATTRIBUTE b CASCADE").await, (Mode::Tables, vec!["typed_pt".into(), "uses_pt".into()]));
        assert_eq!(sorted("ALTER TYPE pt ALTER ATTRIBUTE b TYPE int CASCADE").await, (Mode::Tables, vec!["typed_pt".into(), "uses_pt".into()]));
        for sql in ["ALTER TYPE pv ADD ATTRIBUTE c int", "ALTER TYPE pv RENAME ATTRIBUTE a TO a2"] {
            assert_eq!(planned(env, &t, sql).await.0, Mode::None, "{sql}");
        }
        // A type the catalog doesn't have (as the name reads here): asked.
        let p = env.plan(&t, &["ALTER TYPE no_such_type DROP ATTRIBUTE b".to_owned()]).await;
        assert_eq!(p[0].mode, Mode::Unknown);
        assert_eq!(serde_json::to_value(&p[0].why).unwrap(), json!({ "why": "dependents", "what": "type" }));

        // Run: the values that go are in the backup; with the field put back, it restores them.
        let before = env.list(id).len();
        t.run_backup("ALTER TYPE pv DROP ATTRIBUTE b", Choice::Auto).await.unwrap();
        assert_eq!(env.list(id).len(), before + 1);
        assert_eq!(t.rows("SELECT (x).a, xs::text FROM uses_pv").await, [["1", "{(2)}"]], "the field went");
        let e = env.last(id);
        t.ok("ALTER TYPE pv ADD ATTRIBUTE b numeric").await;
        restore(env, id, &e).await;
        assert_eq!(t.rows("SELECT (x).b::text, (xs[1]).b::text FROM uses_pv").await, [["2.5", "3.5"]]);
        assert_eq!(t.rows("SELECT ((o).inner_v).b::text FROM uses_outer1").await, [["4.5"]]);
        assert_eq!(t.rows("SELECT (((o).o).inner_v).b::text FROM uses_outer2").await, [["6.5"]]);

        // Converted values (2.7 becomes 3) in the table made OF pt, the old ones back from the
        // backup. (The server refuses this while a plain column uses pt.)
        t.ok("DROP TABLE uses_pt").await;
        assert_eq!(sorted("ALTER TYPE pt ALTER ATTRIBUTE b TYPE int CASCADE").await, (Mode::Tables, vec!["typed_pt".into()]));
        t.run_backup("ALTER TYPE pt ALTER ATTRIBUTE b TYPE int CASCADE", Choice::Auto).await.unwrap();
        assert_eq!(t.rows("SELECT b::text FROM typed_pt").await, [["3"]]);
        let e = env.last(id);
        t.ok("ALTER TYPE pt ALTER ATTRIBUTE b TYPE numeric CASCADE").await;
        restore(env, id, &e).await;
        assert_eq!(t.rows("SELECT b::text FROM typed_pt").await, [["2.7"]]);
    })
    .await;
}

/// `DROP TYPE x CASCADE` where x is inside a composite type a table uses: found one and two
/// levels down.
#[tokio::test]
async fn drop_type_cascade_through_composite_types() {
    own_db(DbKind::Postgres, "pg_type_nested", async |env, id, _| {
        let t = env.tab(id).await;
        types(&t).await;
        let tables = |sql: &'static str| {
            let (env, t) = (env, &t);
            async move {
                let (mode, mut tables) = planned(env, t, sql).await;
                tables.sort();
                (mode, tables)
            }
        };
        // One level: outer1 holds pv; two levels: outer2 holds outer1.
        assert_eq!(tables("DROP TYPE outer1 CASCADE").await, (Mode::Tables, vec!["uses_outer1".into(), "uses_outer2".into()]));
        assert_eq!(tables("DROP TYPE pv CASCADE").await, (Mode::Tables, vec!["uses_outer1".into(), "uses_outer2".into(), "uses_pv".into()]));
        let before = env.list(id).len();
        t.run_backup("DROP TYPE pv CASCADE", Choice::Auto).await.unwrap();
        let e = env.last(id);
        assert_eq!(env.list(id).len(), before + 1);
        for name in ["uses_pv", "uses_outer1", "uses_outer2"] {
            assert!(e.tables.iter().any(|x| x.name == name && x.rows == 1), "{name}: {:?}", e.tables);
        }
    })
    .await;
}
