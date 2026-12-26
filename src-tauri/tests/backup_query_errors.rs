//! A catalog query of the backup plan that fails is not an answer of "nothing there". Until
//! 2.0.0 three of them were taken so, and the statement ran with less backed up and less asked:
//! the list of what a MariaDB database holds that no backup can hold (system-versioned tables,
//! sequences) when it is dropped, the session's current database on MySQL (after a `USE`, the
//! names were looked for in the connection's database instead), and SQLite's look-up of a table
//! while another program holds the file (`DROP TABLE IF EXISTS t` ran without a backup once the
//! file was free). Now the plan fails with the error, and the statement isn't run.
//!
//! The failing query is made so by a connection that refuses the statements named (as a time
//! limit or a lock would), except for SQLite, whose file a second connection really holds.
//! Needs `TEST_MARIADB_URL` (root), and `TEST_MYSQL_URL` with `TEST_MYSQL_ROOT_URL`; SQLite always.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::disallowed_methods)]

mod backup_common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use backup_common::*;
use db_client_lib::backup::before::{self, Choice, Plan};
use db_client_lib::backup::scope;
use db_client_lib::drivers::*;
use db_client_lib::error::{DbError, DbResult};
use db_client_lib::value::QueryResult;

async fn rel(env: &Env, sid: &str) -> Arc<dyn RelationalConnection> {
    env.state.session(sid).await.unwrap().relational().unwrap().clone()
}

/// A connection that refuses the catalog queries `fails` picks, as a server's time limit
/// (MariaDB 1969) would, and passes everything else on.
struct Refusing<'a> {
    conn: &'a dyn RelationalConnection,
    fails: fn(&str) -> bool,
}

impl Refusing<'_> {
    fn check(&self, sql: &str) -> DbResult<()> {
        if (self.fails)(sql) {
            return Err(DbError::query("Query execution was interrupted (max_statement_time exceeded)").with_code("1969 (70100)"));
        }
        Ok(())
    }
}

#[async_trait]
impl DatabaseConnection for Refusing<'_> {
    async fn server_version(&self) -> DbResult<String> {
        self.conn.server_version().await
    }
    async fn ping(&self) -> DbResult<()> {
        self.conn.ping().await
    }
    async fn list_databases(&self) -> DbResult<Vec<String>> {
        self.conn.list_databases().await
    }
    async fn close(&self) -> DbResult<()> {
        self.conn.close().await
    }
}

#[async_trait]
impl RelationalConnection for Refusing<'_> {
    async fn text_rows(&self, sql: &str) -> DbResult<TextRows> {
        self.check(sql)?;
        self.conn.text_rows(sql).await
    }
    async fn list_schemas(&self, database: &str) -> DbResult<Vec<String>> {
        self.conn.list_schemas(database).await
    }
    async fn list_tables(&self, database: &str, schema: Option<&str>) -> DbResult<Vec<TableInfo>> {
        self.conn.list_tables(database, schema).await
    }
    async fn list_columns(&self, table: &TableRef) -> DbResult<Vec<ColumnInfo>> {
        self.conn.list_columns(table).await
    }
    async fn completion_schema(&self, database: &str) -> DbResult<Vec<CompletionTable>> {
        self.conn.completion_schema(database).await
    }
    async fn fetch_page(&self, req: &PageRequest) -> DbResult<QueryResult> {
        self.conn.fetch_page(req).await
    }
    async fn count_rows(&self, table: &TableRef, filter: Option<&str>) -> DbResult<u64> {
        self.conn.count_rows(table, filter).await
    }
    async fn table_meta(&self, table: &TableRef) -> DbResult<db_client_lib::edit::TableMeta> {
        self.conn.table_meta(table).await
    }
    async fn prepared_columns(&self, sql: &str) -> DbResult<Vec<PreparedColumn>> {
        self.conn.prepared_columns(sql).await
    }
    async fn exec_params(&self, sql: &str, params: Vec<db_client_lib::edit::Param>) -> DbResult<ParamResult> {
        self.check(sql)?;
        self.conn.exec_params(sql, params).await
    }
    async fn execute(&self, sql: &str, max_rows: usize) -> DbResult<Vec<QueryResult>> {
        self.check(sql)?;
        self.conn.execute(sql, max_rows).await
    }
    async fn fetch_more(&self, max_rows: usize) -> DbResult<QueryResult> {
        self.conn.fetch_more(max_rows).await
    }
    async fn stream_rows(&self, sql: &str, tx: RowSender) -> DbResult<u64> {
        self.check(sql)?;
        self.conn.stream_rows(sql, tx).await
    }
    async fn cancel(&self) -> DbResult<bool> {
        self.conn.cancel().await
    }
    fn tx_status(&self) -> TxStatus {
        self.conn.tx_status()
    }
    async fn alive(&self) -> bool {
        self.conn.alive().await
    }
}

async fn plan(conn: &dyn RelationalConnection, db: &str, sql: &str) -> DbResult<Plan> {
    let kind = DbKind::Mysql;
    before::plan_scope(kind, conn, Some(db), scope::analyze(kind, sql), false, 100 * 1024 * 1024, false).await
}

fn named(p: &Plan) -> Vec<String> {
    let mut v: Vec<String> = p.not_backed_up.iter().flat_map(|n| n.names.iter().map(|x| format!("{} {x}", n.what))).collect();
    v.sort();
    v
}

/// MariaDB `DROP DATABASE`: when the list of its system-versioned tables and sequences can't be
/// read, the plan fails (it used to say there were none, and the database went without a
/// question).
#[tokio::test]
async fn drop_database_when_the_lost_cant_be_listed() {
    for var in ["TEST_MARIADB_URL", "TEST_MARIADB1011_URL"] {
        own_db_on(var, "lost_list", async |env, id, db| {
            let t = env.tab(id).await;
            t.ok("CREATE TABLE plain (id int PRIMARY KEY)").await;
            t.ok("CREATE TABLE hv (id int PRIMARY KEY) WITH SYSTEM VERSIONING").await;
            t.ok("CREATE SEQUENCE sq").await;
            let conn = rel(env, &t.sid).await;
            let sql = format!("DROP DATABASE `{db}`");
            let p = plan(&*conn, db, &sql).await.unwrap();
            assert_eq!(named(&p), ["sequence sq", "systemVersioned hv"], "{var}");
            let refusing = Refusing { conn: &*conn, fails: |s| s.contains("'SYSTEM VERSIONED'") };
            match plan(&refusing, db, &sql).await {
                Err(e) => assert_eq!(e.code.as_deref(), Some("1969 (70100)"), "{var}: {e}"),
                Ok(p) => panic!("{var}: planned without the list: {:?} {:?}", p.mode, named(&p)),
            }
            // Nothing else changed: the list read again names them.
            assert_eq!(named(&plan(&*conn, db, &sql).await.unwrap()), ["sequence sq", "systemVersioned hv"], "{var}");
        })
        .await;
    }
}

/// MySQL, after `USE` of another database: when the session's database can't be read, the plan
/// fails (it used to look in the connection's database, find nothing, and let
/// `DROP TABLE IF EXISTS` go without a backup). No database chosen at all (NULL): the
/// connection's, as before.
#[tokio::test]
async fn current_database_unreadable() {
    own_db(DbKind::Mysql, "current_database_unreadable", async |env, id, db| {
        let t = env.tab(id).await;
        let other = format!("{db}_2");
        t.ok(&format!("CREATE TABLE `{other}`.t (id int PRIMARY KEY)")).await;
        t.ok(&format!("INSERT INTO `{other}`.t VALUES (1), (2)")).await;
        t.ok(&format!("USE `{other}`")).await;
        let conn = rel(env, &t.sid).await;
        let sql = "DROP TABLE IF EXISTS t";
        let p = plan(&*conn, db, sql).await.unwrap();
        assert_eq!(p.tables.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), ["t"]);
        assert_eq!(p.resolved[0].0.database, other);
        let refusing = Refusing { conn: &*conn, fails: |s| s == "SELECT DATABASE()" };
        match plan(&refusing, db, sql).await {
            Err(e) => assert_eq!(e.code.as_deref(), Some("1969 (70100)"), "{e}"),
            Ok(p) => panic!("planned in the connection's database: {:?} {:?}", p.mode, p.tables),
        }
        // No database chosen (the one in use was dropped): the connection's.
        t.ok(&format!("CREATE TABLE `{db}`.t (id int PRIMARY KEY)")).await;
        let gone = format!("{db}_3");
        t.ok(&format!("CREATE DATABASE `{gone}`")).await;
        t.ok(&format!("USE `{gone}`")).await;
        t.ok(&format!("DROP DATABASE `{gone}`")).await;
        assert_eq!(t.rows("SELECT DATABASE()").await, [["∅"]]);
        let p = plan(&*conn, db, sql).await.unwrap();
        assert_eq!(p.resolved.iter().map(|(x, _)| (x.database.as_str(), x.name.as_str())).collect::<Vec<_>>(), [(db, "t")]);
    })
    .await;
}

/// SQLite: another program holds the file (`BEGIN EXCLUSIVE`) longer than the wait for it. The
/// look-up of the table fails, and so does the statement: it isn't run, and once the file is
/// free the table is still there with its rows (it used to be taken for missing, and with
/// `IF EXISTS` dropped without a backup as soon as the file was free). A database not attached
/// is still no such table.
#[tokio::test]
async fn sqlite_file_held_by_another_program() {
    let env = Env::new();
    let file = env.dir.join(format!("held_{}.sqlite", short()));
    rusqlite::Connection::open(&file).unwrap().execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'a'), (2, 'b');").unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(file.to_string_lossy().into_owned());
    let id = env.add(cfg, None).await;
    let tab = env.tab(&id).await;
    assert_eq!(tab.rows("SELECT count(*) FROM t").await, [["2"]]);

    // Not attached: no such table, as before (the statement says so itself).
    let conn = rel(&env, &tab.sid).await;
    let kind = DbKind::Sqlite;
    let p = before::plan_scope(kind, &*conn, None, scope::analyze(kind, "DROP TABLE IF EXISTS nosuch.t"), false, 100 << 20, false).await.unwrap();
    assert!(p.tables.is_empty() && !p.needs_decision, "{p:?}");
    drop(conn);

    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (free_tx, free_rx) = std::sync::mpsc::channel::<()>();
    let path = file.clone();
    let holder = std::thread::spawn(move || {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch("BEGIN EXCLUSIVE").unwrap();
        held_tx.send(()).unwrap();
        let _ = free_rx.recv();
        c.execute_batch("ROLLBACK").unwrap();
    });
    held_rx.recv().unwrap();
    let started = Instant::now();
    let run = tab.run_backup("DROP TABLE IF EXISTS t", Choice::Auto);
    // Freed once the look-up has given up (the driver waits 5 s for the file): the statement
    // itself would go through then.
    let free = async {
        tokio::time::sleep(Duration::from_millis(6500)).await;
        free_tx.send(()).unwrap();
    };
    let (r, ()) = tokio::join!(run, free);
    holder.join().unwrap();
    println!("after {:?}: {:?}", started.elapsed(), r.as_ref().map(|o| o.results.len()).map_err(|e| (e.code.clone(), e.message.clone())));
    assert!(r.is_err(), "ran while the file was held");
    assert_eq!(tab.rows("SELECT count(*) FROM t").await, [["2"]]);
    assert!(env.list(&id).is_empty());
}
