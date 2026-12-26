//! The SQL export of a whole MySQL / MariaDB database loads back into an empty database in one
//! go when a view calls one of the database's functions: functions and procedures come before
//! the views, as in mysqldump's files (a function's body isn't checked when it's created, a
//! view's is).
//!
//! MySQL 5.7 (`TEST_MYSQL57_URL`), MySQL 8.4 (`TEST_MYSQL84_URL`) and MariaDB
//! (`TEST_MARIADB_URL`), as root; SKIPPED when unset. Databases `v118_…`, dropped.

mod backup_common;

use std::sync::Arc;

use backup_common::{own_db_on, short, Env};
use futures_util::FutureExt;
use db_client_lib::drivers::{AnyConnection, DbKind, RelationalConnection};
use db_client_lib::transfer::dump::{self, Content, DumpRequest};
use db_client_lib::transfer::job::Job;
use db_client_lib::transfer::sqlfile::{self, SqlFileRequest};

async fn open(env: &Env, id: &str, db: &str) -> Arc<dyn RelationalConnection> {
    match env.state.open_dedicated(id, Some(db)).await.unwrap() {
        AnyConnection::Relational(c) => c,
        _ => panic!("not relational"),
    }
}

/// A table with a trigger, a function, a procedure and a view that calls the function (and one
/// on that view). Exported whole, with and without `DROP … IF EXISTS` before each CREATE, and
/// loaded into an empty database stopping at the first error: it loads to the end, with all of
/// them there and the rows as they were.
async fn view_calling_a_function(var: &str, test: &str) {
    own_db_on(var, test, async |env, id, db| {
        let t = env.tab(id).await;
        for s in [
            "CREATE TABLE ord (id int PRIMARY KEY, amount int)",
            "INSERT INTO ord VALUES (1, 10), (2, 20)",
            "CREATE TABLE logt (id int AUTO_INCREMENT PRIMARY KEY, ord_id int)",
            "CREATE FUNCTION f_dbl(x int) RETURNS int DETERMINISTIC RETURN x * 2",
            "CREATE PROCEDURE p_count() SELECT count(*) FROM ord",
            "CREATE VIEW v_ord AS SELECT id, f_dbl(amount) AS dbl FROM ord",
            "CREATE VIEW v_big AS SELECT id FROM v_ord WHERE dbl > 30",
            "CREATE TRIGGER ord_ai AFTER INSERT ON ord FOR EACH ROW INSERT INTO logt (ord_id) VALUES (NEW.id)",
        ] {
            t.ok(s).await;
        }
        for drop_existing in [false, true] {
            let into = format!("{db}_in");
            t.ok(&format!("CREATE DATABASE `{into}`")).await;
            let r = std::panic::AssertUnwindSafe(async {
                let c = open(env, id, db).await;
                let req = DumpRequest {
                    database: db.into(),
                    schema: None,
                    tables: None,
                    content: Content::Both,
                    path: env.dir.join(format!("{}.sql", short())).display().to_string(),
                    drop_existing,
                    rows_per_insert: 100,
                };
                dump::run(c.clone(), DbKind::Mysql, &req, &Job::quiet()).await.unwrap();
                let _ = c.close().await;
                let c = open(env, id, &into).await;
                let load = SqlFileRequest { path: req.path.clone(), encoding: None, skip_errors: false, ask_encoding: false };
                let s = sqlfile::run(c.clone(), DbKind::Mysql, &load, &Job::quiet()).await;
                let _ = c.close().await;
                let s = s.unwrap_or_else(|e| panic!("{var}, DROP {drop_existing}: {e:?}"));
                let at = |q: &str| q.replace("{in}", &into);
                let got = [
                    t.rows(&at("SELECT ROUTINE_TYPE, ROUTINE_NAME FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = '{in}' ORDER BY 1, 2")).await,
                    t.rows(&at("SELECT TABLE_NAME FROM information_schema.VIEWS WHERE TABLE_SCHEMA = '{in}' ORDER BY 1")).await,
                    t.rows(&at("SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = '{in}'")).await,
                    t.rows(&at("SELECT id, dbl FROM `{in}`.v_ord ORDER BY id")).await,
                    t.rows(&at("SELECT id FROM `{in}`.v_big")).await,
                    t.rows(&at("SELECT count(*) FROM `{in}`.logt")).await,
                ];
                let want: [Vec<Vec<&str>>; 6] = [
                    vec![vec!["FUNCTION", "f_dbl"], vec!["PROCEDURE", "p_count"]],
                    vec![vec!["v_big"], vec!["v_ord"]],
                    vec![vec!["ord_ai"]],
                    vec![vec!["1", "20"], vec!["2", "40"]],
                    vec![vec!["2"]],
                    vec![vec!["0"]],
                ];
                assert_eq!(got, want, "{var}, DROP {drop_existing}: {s:?}");
            })
            .catch_unwind()
            .await;
            t.ok(&format!("DROP DATABASE `{into}`")).await;
            if let Err(p) = r {
                std::panic::resume_unwind(p);
            }
        }
    })
    .await;
}

#[tokio::test]
async fn view_calling_a_function_mysql_57() {
    view_calling_a_function("TEST_MYSQL57_URL", "view_calling_a_function_mysql_57").await;
}

#[tokio::test]
async fn view_calling_a_function_mysql_84() {
    view_calling_a_function("TEST_MYSQL84_URL", "view_calling_a_function_mysql_84").await;
}

#[tokio::test]
async fn view_calling_a_function_mariadb() {
    view_calling_a_function("TEST_MARIADB_URL", "view_calling_a_function_mariadb").await;
}
