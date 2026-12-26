//! Statement heads that change data without looking like it, read from the text alone (no
//! server needed): MariaDB's own forms (`SET STATEMENT … FOR`, `CREATE OR REPLACE TABLE /
//! DATABASE`, `ALTER ONLINE / IGNORE TABLE`, blocks run outside a program, `DELETE HISTORY`) and
//! PostgreSQL statements that run a data-modifying query inside another one (`CREATE TABLE … AS
//! WITH d AS (DELETE …)`, `COPY (DELETE …) TO`, a CTE with CTEs of its own, the whole statement
//! in parentheses), plus `ALTER TYPE … DROP ATTRIBUTE`.
//!
//! Each is read as what it runs, for the backup before changes and for manual-commit mode, and
//! what read as nothing to back up before still does. On a server known to be MySQL (which
//! refuses MariaDB's forms as syntax errors) they are read as before.

use db_client_lib::backup::scope::{analyze, read, Scope};
use db_client_lib::drivers::DbKind::{self, Mysql, Postgres, Sqlite};
use db_client_lib::error::DbError;
use db_client_lib::transaction::{commits_midway, is_transaction_control, never_ran, opens_transaction};
use serde_json::{json, Value};

const MARIADB: Option<&str> = Some("MariaDB 11.8.3");
const MYSQL: Option<&str> = Some("MySQL 8.4.3");

fn on(version: Option<&str>, sql: &str) -> Value {
    serde_json::to_value(read(Mysql, sql).scope(version, false)).unwrap()
}

fn text(kind: DbKind, sql: &str) -> Value {
    serde_json::to_value(analyze(kind, sql)).unwrap()
}

/// The tables whose data can go, as `name` or `schema.name`.
fn data(s: &Value) -> Vec<String> {
    s["targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["effect"] == "data")
        .map(|t| match t["schema"].as_str() {
            Some(sc) => format!("{sc}.{}", t["name"].as_str().unwrap()),
            None => t["name"].as_str().unwrap().to_owned(),
        })
        .collect()
}

/// Nothing to back up and nothing unknown.
fn harmless(s: &Value) -> bool {
    let empty = |k: &str| s[k].as_array().is_none_or(|a| a.is_empty());
    empty("targets") && s["unknown"].is_null() && empty("droppedSchemas") && empty("droppedDatabases") && empty("droppedIndexes") && empty("droppedObjects")
}

fn program(keyword: &str) -> Value {
    json!({ "why": "program", "keyword": keyword })
}

#[test]
fn set_statement_runs_the_statement_after_for() {
    for v in [MARIADB, None] {
        for (sql, tables) in [
            ("SET STATEMENT max_statement_time=60 FOR DELETE FROM victim", vec!["victim"]),
            ("set statement max_statement_time=60, sql_mode='' for truncate victim", vec!["victim"]),
            ("SET STATEMENT max_statement_time=60 FOR DROP TABLE victim", vec!["victim"]),
            ("SET STATEMENT max_statement_time=60 FOR ANALYZE DELETE FROM victim", vec!["victim"]),
            ("SET STATEMENT a=1 FOR SET STATEMENT b=2 FOR UPDATE victim SET x = 1", vec!["victim"]),
            // A FOR inside the values' parentheses isn't the one.
            ("SET STATEMENT max_statement_time=(SELECT 1 FROM t FOR UPDATE) FOR DELETE FROM victim", vec!["victim"]),
            ("SET STATEMENT max_statement_time=60 FOR ALTER TABLE victim DROP COLUMN b", vec!["victim"]),
        ] {
            assert_eq!(data(&on(v, sql)), tables, "{sql}");
        }
        let s = on(v, "SET STATEMENT max_statement_time=60 FOR BEGIN NOT ATOMIC DELETE FROM victim; END");
        assert_eq!(s["unknown"], program("begin not atomic"));
        // The rows of a WHERE are still read again for a rows backup.
        let s = on(v, "SET STATEMENT max_statement_time=60 FOR DELETE FROM victim WHERE id = 3");
        assert_eq!(s["rows"]["whereSql"], "id = 3", "{s}");
        // EXPLAIN without ANALYZE runs nothing; a SELECT changes nothing.
        for sql in ["SET STATEMENT max_statement_time=60 FOR EXPLAIN DELETE FROM victim", "SET STATEMENT max_statement_time=60 FOR SELECT * FROM victim"] {
            assert!(harmless(&on(v, sql)), "{sql}");
        }
        // No FOR: can't be read (the server refuses it too).
        assert_eq!(on(v, "SET STATEMENT max_statement_time=60")["unknown"], json!({ "why": "unreadable" }));
    }
}

#[test]
fn create_or_replace_drops_what_was_there() {
    for v in [MARIADB, None] {
        for sql in ["CREATE OR REPLACE TABLE victim (id INT PRIMARY KEY)", "create or replace table victim AS SELECT 1 AS id", "CREATE OR REPLACE TABLE victim LIKE other"] {
            let s = on(v, sql);
            assert_eq!(data(&s), ["victim"], "{sql}");
            // Not there: nothing to back up and nothing asked (the script makes it).
            assert_eq!(s["created"], json!(["victim"]), "{sql}");
            assert_eq!(s["op"], "dropTable", "{sql}");
        }
        assert_eq!(data(&on(v, "CREATE OR REPLACE TABLE shop.victim (id INT)")), ["shop.victim"]);
        for sql in ["CREATE OR REPLACE DATABASE p", "CREATE OR REPLACE SCHEMA p", "create or replace database if not exists p"] {
            assert_eq!(on(v, sql)["droppedSchemas"], json!(["p"]), "{sql}");
        }
        // Everything else CREATE OR REPLACE makes drops no data.
        for sql in [
            "CREATE OR REPLACE TEMPORARY TABLE tmp (id INT)",
            "CREATE OR REPLACE VIEW v AS SELECT 1",
            "CREATE OR REPLACE ALGORITHM=MERGE VIEW v AS SELECT 1",
            "CREATE OR REPLACE PROCEDURE p() SELECT 1",
            "CREATE OR REPLACE FUNCTION f() RETURNS INT RETURN 1",
            "CREATE OR REPLACE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.a = 1",
            "CREATE OR REPLACE SEQUENCE s",
            "CREATE OR REPLACE INDEX ix ON t (a)",
            "CREATE OR REPLACE USER u",
            "CREATE OR REPLACE ROLE r",
            "CREATE OR REPLACE SERVER srv FOREIGN DATA WRAPPER mysql OPTIONS (HOST 'h')",
            "CREATE OR REPLACE EVENT e ON SCHEDULE EVERY 1 DAY DO SELECT 1",
            "CREATE TABLE t (id INT)",
        ] {
            let s = on(v, sql);
            assert!(data(&s).is_empty() && s["unknown"].is_null() && s["droppedSchemas"] == json!([]), "{sql}: {s}");
        }
    }
}

#[test]
fn alter_online_and_ignore() {
    for v in [MARIADB, None] {
        let effect = |sql: &str| on(v, sql)["targets"][0]["effect"].clone();
        assert_eq!(effect("ALTER ONLINE TABLE victim DROP COLUMN a"), "data");
        assert_eq!(effect("ALTER ONLINE IGNORE TABLE victim DROP COLUMN a"), "data");
        // IGNORE deletes the rows a new unique key refuses: data, whatever the action.
        assert_eq!(effect("ALTER IGNORE TABLE victim ADD UNIQUE (a)"), "data");
        assert_eq!(effect("ALTER ONLINE IGNORE TABLE victim ADD INDEX (a)"), "data");
        assert_eq!(effect("ALTER ONLINE TABLE victim ADD INDEX (a)"), "structure");
        assert_eq!(effect("ALTER TABLE victim ADD UNIQUE (a)"), "structure");
    }
}

#[test]
fn blocks_run_a_program() {
    for v in [MARIADB, None] {
        for (sql, keyword) in [
            ("BEGIN NOT ATOMIC DELETE FROM victim; END", "begin not atomic"),
            ("begin not atomic\n  update victim set a = 1;\nend", "begin not atomic"),
            // sql_mode=ORACLE.
            ("BEGIN DELETE FROM victim; END", "begin … end"),
            ("DECLARE x INT := 1; BEGIN DELETE FROM victim; END", "begin … end"),
            ("DECLARE BEGIN DELETE FROM victim; END", "declare … begin"),
        ] {
            assert_eq!(on(v, sql)["unknown"], program(keyword), "{sql}");
        }
        // Starting a transaction is still transaction control, nothing to back up.
        for sql in ["BEGIN", "BEGIN WORK", "begin;", "BEGIN -- go\n", "START TRANSACTION", "START TRANSACTION READ ONLY", "START TRANSACTION WITH CONSISTENT SNAPSHOT"] {
            assert!(harmless(&on(v, sql)), "{sql}");
        }
        // A one-transaction script: its UPDATE is backed up as before (no question).
        let s = on(v, "BEGIN; UPDATE victim SET a = 5 WHERE id = 1; COMMIT");
        assert_eq!(data(&s), ["victim"]);
        assert_eq!(s["unknown"], json!({ "why": "transaction", "keyword": "begin" }));
        // A definition read as 1.18.0 read it (not confirmed by a server): the blocks nested in its
        // body don't count as programs of their own.
        let def = "CREATE PROCEDURE p() BEGIN DECLARE x INT DEFAULT 0; BEGIN SELECT 1; END; BEGIN DECLARE y INT; SELECT 2; END; END";
        assert!(on(v, def)["unknown"].is_null(), "{}", on(v, def));
    }
}

#[test]
fn delete_history_is_about_the_history() {
    for v in [MARIADB, None] {
        for (sql, table) in [("DELETE HISTORY FROM h", "h"), ("delete history from shop.h before system_time '2024-01-01'", "shop.h")] {
            let s = on(v, sql);
            assert_eq!(s["unknown"], json!({ "why": "history", "table": table }), "{sql}");
            assert_eq!(data(&s), [table], "{sql}");
        }
    }
}

/// MySQL before 5.7 still takes `ALTER IGNORE TABLE` (5.7 dropped it), deleting the rows a new
/// unique key refuses: read as MariaDB's. 5.7 and later refuse it; a version without its three
/// numbers is read as before.
#[test]
fn mysql_56_alter_ignore_deletes_rows() {
    for v in ["MySQL 5.6.51", "MySQL 5.5.62-log", "MySQL 5.6.10"] {
        let effect = |sql: &str| on(Some(v), sql)["targets"][0]["effect"].clone();
        assert_eq!(effect("ALTER IGNORE TABLE victim ADD UNIQUE (a)"), "data", "{v}");
        assert_eq!(effect("alter ignore table victim add unique key (a, b)"), "data", "{v}");
        assert_eq!(effect("ALTER TABLE victim ADD UNIQUE (a)"), "structure", "{v}");
        // MariaDB's ONLINE isn't MySQL's: as before.
        assert!(on(Some(v), "ALTER ONLINE TABLE victim DROP COLUMN a")["targets"].as_array().is_none_or(|t| t.is_empty()), "{v}");
    }
    for v in ["MySQL 5.7.44", "MySQL 8.4.3", "MySQL 5.6"] {
        let s = on(Some(v), "ALTER IGNORE TABLE victim ADD UNIQUE (a)");
        assert!(harmless(&s) || s["unknown"].is_null() && data(&s).is_empty(), "{v}: {s}");
    }
}

/// A server known to be MySQL refuses these as syntax errors: read as before, nothing backed up
/// (that backup would be of no use) and nothing asked that wasn't.
#[test]
fn mysql_reads_them_as_before() {
    for sql in [
        "SET STATEMENT max_statement_time=60 FOR DELETE FROM victim",
        "CREATE OR REPLACE TABLE victim (id INT)",
        "CREATE OR REPLACE DATABASE p",
        "ALTER ONLINE TABLE victim DROP COLUMN a",
        "ALTER IGNORE TABLE victim ADD UNIQUE (a)",
        "BEGIN NOT ATOMIC DELETE FROM victim; END",
        "DECLARE BEGIN DELETE FROM victim; END",
    ] {
        let s = on(MYSQL, sql);
        assert!(harmless(&s) || s["unknown"].is_null() && data(&s).is_empty(), "{sql}: {s}");
    }
    // As 1.18.0 read it: HISTORY taken for a table's name.
    assert_eq!(data(&on(MYSQL, "DELETE HISTORY FROM h")), ["HISTORY"]);
}

/// Manual-commit mode, MySQL and MariaDB: LOAD DATA and LOAD XML write rows, so a transaction is
/// opened first and a rollback takes them back. LOAD INDEX INTO CACHE and PostgreSQL's LOAD
/// (a library) write none: as before.
#[test]
fn load_data_opens_a_transaction() {
    for sql in [
        "LOAD DATA INFILE '/var/lib/mysql-files/a.csv' INTO TABLE victim",
        "load data local infile 'a.csv' replace into table victim fields terminated by ','",
        "LOAD DATA LOW_PRIORITY INFILE 'a.csv' IGNORE INTO TABLE victim",
        "/* bulk */ LOAD XML INFILE 'a.xml' INTO TABLE victim ROWS IDENTIFIED BY '<row>'",
    ] {
        assert!(opens_transaction(Mysql, sql), "{sql}");
        assert!(!is_transaction_control(Mysql, sql), "{sql}");
    }
    for sql in ["LOAD INDEX INTO CACHE victim", "load index into cache victim, other IGNORE LEAVES"] {
        assert!(!opens_transaction(Mysql, sql), "{sql}");
    }
    assert!(!opens_transaction(DbKind::Postgres, "LOAD 'auto_explain'"));
}

#[test]
fn manual_commit_reads_what_runs() {
    // Opens a transaction first, so a rollback takes it back.
    for sql in [
        "SET STATEMENT max_statement_time=60 FOR DELETE FROM victim",
        "SET STATEMENT a=1 FOR SET STATEMENT b=2 FOR UPDATE victim SET x = 1",
        "BEGIN NOT ATOMIC DELETE FROM victim; END",
        "BEGIN DELETE FROM victim; END",
        "DECLARE BEGIN DELETE FROM victim; END",
        "SET STATEMENT max_statement_time=60 FOR BEGIN NOT ATOMIC DELETE FROM victim; END",
    ] {
        assert!(opens_transaction(Mysql, sql), "{sql}");
        assert!(!is_transaction_control(Mysql, sql), "{sql}");
    }
    // Session settings don't.
    for sql in ["SET STATEMENT max_statement_time=60 FOR SHOW TABLES", "SET sql_mode = ''", "SET @a = 1", "SET NAMES utf8mb4"] {
        assert!(!opens_transaction(Mysql, sql), "{sql}");
    }
    // Transaction control stays so.
    for sql in ["BEGIN", "BEGIN WORK", "begin;", "BEGIN; UPDATE victim SET a = 1; COMMIT", "START TRANSACTION READ ONLY", "SET STATEMENT max_statement_time=60 FOR COMMIT"] {
        assert!(is_transaction_control(Mysql, sql), "{sql}");
        assert!(!opens_transaction(Mysql, sql), "{sql}");
    }
    // What commits on its own, as what it runs.
    assert!(!commits_midway(Mysql, "SET STATEMENT max_statement_time=60 FOR DELETE FROM victim"));
    assert!(commits_midway(Mysql, "SET STATEMENT max_statement_time=60 FOR ALTER TABLE victim DROP COLUMN b"));
    assert!(commits_midway(Mysql, "BEGIN NOT ATOMIC CREATE TABLE x (id INT); END"));
    // A syntax error of one statement ran nothing, as what it runs; a block may have run part.
    let mut syntax = DbError::query("You have an error in your SQL syntax");
    syntax.code = Some("1064 (42000)".into());
    assert!(never_ran(Mysql, "SET STATEMENT max_statement_time=60 FOR DELETE FROM victim WHERE", &syntax));
    assert!(!never_ran(Mysql, "SET STATEMENT max_statement_time=60 FOR CALL p()", &syntax));
    assert!(!never_ran(Mysql, "SET STATEMENT max_statement_time=60 FOR BEGIN NOT ATOMIC DELETE FROM victim; bad; END", &syntax));
}

/// PostgreSQL's and SQLite's BEGIN forms are as they were.
#[test]
fn other_databases_begin_as_before() {
    for (kind, sql) in [
        (Postgres, "BEGIN ISOLATION LEVEL SERIALIZABLE"),
        (Postgres, "BEGIN READ ONLY"),
        (Postgres, "BEGIN TRANSACTION"),
        (Postgres, "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ WRITE, DEFERRABLE"),
        (Postgres, "DECLARE c CURSOR FOR SELECT * FROM victim"),
        (Sqlite, "BEGIN IMMEDIATE"),
        (Sqlite, "BEGIN EXCLUSIVE TRANSACTION"),
        (Sqlite, "BEGIN DEFERRED"),
    ] {
        assert!(harmless(&text(kind, sql)), "{sql}");
        assert!(is_transaction_control(kind, sql) || sql.starts_with("DECLARE"), "{sql}");
        assert!(!opens_transaction(kind, sql) || sql.starts_with("DECLARE"), "{sql}");
    }
}

#[test]
fn postgres_writes_inside_other_statements() {
    for sql in [
        "CREATE TABLE arch AS WITH d AS (DELETE FROM victim RETURNING *) SELECT * FROM d",
        "CREATE TEMP TABLE arch AS WITH d AS (DELETE FROM victim RETURNING *) SELECT * FROM d",
        "CREATE UNLOGGED TABLE IF NOT EXISTS arch (id, v) AS WITH d AS (DELETE FROM victim RETURNING *) SELECT * FROM d",
        "EXPLAIN ANALYZE CREATE TABLE arch AS WITH d AS (DELETE FROM victim RETURNING *) SELECT * FROM d",
        "COPY (DELETE FROM victim RETURNING *) TO STDOUT",
        "COPY (WITH d AS (DELETE FROM victim RETURNING *) SELECT * FROM d) TO STDOUT WITH (FORMAT csv)",
        "WITH a AS (WITH b AS (SELECT 1) DELETE FROM victim RETURNING *) SELECT * FROM a",
        "(WITH d AS (DELETE FROM victim RETURNING *) SELECT * FROM d)",
        "((WITH d AS (UPDATE victim SET v = 'x' RETURNING *) SELECT * FROM d))",
    ] {
        assert_eq!(data(&text(Postgres, sql)), ["victim"], "{sql}");
    }
    assert_eq!(text(Postgres, "CREATE TABLE arch AS EXECUTE p")["unknown"], program("execute"));
    // Only definitions, or reading: nothing.
    for sql in [
        "CREATE RULE r AS ON INSERT TO other DO ALSO DELETE FROM victim",
        "CREATE FUNCTION f() RETURNS void LANGUAGE sql AS $$ DELETE FROM victim $$",
        "CREATE OR REPLACE FUNCTION g() RETURNS void LANGUAGE plpgsql AS $$ BEGIN DELETE FROM victim; END $$",
        "CREATE TABLE arch AS SELECT * FROM victim",
        "CREATE TABLE arch AS TABLE victim WITH NO DATA",
        "CREATE TABLE t (id int GENERATED ALWAYS AS IDENTITY, v text)",
        "COPY victim TO STDOUT",
        "COPY (SELECT * FROM victim) TO STDOUT",
        "(SELECT 1) UNION (SELECT 2)",
        "WITH d AS (SELECT 1) SELECT * FROM d",
    ] {
        let s = text(Postgres, sql);
        assert!(data(&s).is_empty() && s["unknown"].is_null(), "{sql}: {s}");
    }
    // "created": a later statement may use it.
    assert_eq!(text(Postgres, "CREATE TABLE arch AS WITH d AS (DELETE FROM victim RETURNING *) SELECT * FROM d")["created"], json!(["arch"]));
}

#[test]
fn postgres_alter_type() {
    let dropped = |sql: &str| text(Postgres, sql)["droppedObjects"].clone();
    for sql in ["ALTER TYPE pv DROP ATTRIBUTE b", "ALTER TYPE pv DROP ATTRIBUTE IF EXISTS b CASCADE", "ALTER TYPE pv ALTER ATTRIBUTE b TYPE int CASCADE", "ALTER TYPE pv ALTER ATTRIBUTE b SET DATA TYPE int", "ALTER TYPE pv ADD ATTRIBUTE c int, DROP ATTRIBUTE b"] {
        assert_eq!(dropped(sql), json!([{ "what": "TYPE", "schema": null, "name": "pv", "args": null }]), "{sql}");
    }
    assert_eq!(dropped("ALTER TYPE s.pv DROP ATTRIBUTE b")[0]["schema"], "s");
    for sql in ["ALTER TYPE pv ADD ATTRIBUTE c int", "ALTER TYPE pv RENAME ATTRIBUTE a TO a2", "ALTER TYPE pv RENAME TO pw", "ALTER TYPE mood ADD VALUE 'meh'", "ALTER TYPE pv OWNER TO someone", "ALTER TYPE pv SET SCHEMA s"] {
        assert!(harmless(&text(Postgres, sql)), "{sql}");
    }
}

#[test]
fn a_scope_without_these_is_as_before() {
    // The fields added aren't written when empty.
    let s: Scope = analyze(Mysql, "DELETE FROM victim WHERE id = 1");
    let v = serde_json::to_value(&s).unwrap();
    assert!(v.get("replaced").is_none(), "{v}");
}
