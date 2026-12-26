//! Planning a backup asks the catalog many things in one round trip (1.15.1). While it waits for a
//! table somebody else changes, it must not hold another one: that somebody's next statement would
//! be a deadlock, and theirs may be the transaction the server ends. Nor wait longer than 1.15.0.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::disallowed_methods)]

mod backup_common;

use std::time::Duration;

use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::commands::backup::backup_plan_in;
use db_client_lib::drivers::DbKind;

const DELETE: &str = "DELETE FROM @p WHERE id = 1";

fn tables() -> Vec<&'static str> {
    vec![
        "CREATE TABLE @p (id int PRIMARY KEY, v int)",
        "CREATE TABLE @c (id int PRIMARY KEY, p int, v int, FOREIGN KEY (p) REFERENCES @p (id) ON DELETE CASCADE)",
        "CREATE TABLE @c2 (id int PRIMARY KEY, p int, v int, FOREIGN KEY (p) REFERENCES @p (id) ON DELETE CASCADE)",
        "INSERT INTO @p VALUES (1, 0), (2, 0)",
        "INSERT INTO @c VALUES (1, 1, 0)",
        "INSERT INTO @c2 VALUES (1, 1, 0)",
        // Reading a view's definition locks the tables in it.
        "CREATE VIEW @vp AS SELECT id FROM @p",
        "CREATE VIEW @vc AS SELECT id FROM @c",
        "CREATE VIEW @vc2 AS SELECT id FROM @c2",
    ]
}

async fn app(tab: &Tab<'_>, sql: &str, only_plan: bool) -> Result<(), db_client_lib::error::DbError> {
    if only_plan {
        backup_plan_in(&tab.env.state, &tab.sid, None, &[sql.to_owned()], false).await.map(|_| ())
    } else {
        tab.run_backup(sql, Choice::Auto).await.map(|_| ())
    }
}

/// A migration changes `c2`, the app starts, the migration goes
/// on with `c`. It must get through, and so must the app.
#[tokio::test(flavor = "multi_thread")]
async fn a_migration_is_never_the_victim() {
    let pool = std::env::var("TEST_PGBOUNCER_URL").ok().filter(|u| !u.is_empty()).and_then(|u| pg_from(&u)).zip(pg_from_env()).map(|((mut c, p), (direct, _))| {
        c.transaction_pool = Some(true);
        c.database = direct.database;
        (c, p)
    });
    let mut bad = Vec::new();
    for (how, src) in [("direct", pg_from_env()), ("PgBouncer", pool)] {
        let (Some((cfg, pw)), Some((near, near_pw))) = (src, pg_from_env()) else {
            skipped("a_migration_is_never_the_victim", &format!("no server for {how}"));
            continue;
        };
        let env = Env::new();
        let id = env.add(cfg, pw).await;
        let other = env.tab(&env.add(near, near_pw).await).await;
        let schema = format!("n1151b_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let at = |s: &str| s.replace('@', &format!("{schema}."));
        for only_plan in [true, false] {
            other.ok(&format!("CREATE SCHEMA {schema}")).await;
            for s in tables() {
                other.ok(&at(s)).await;
            }
            let tab = env.tab(&id).await;
            other.ok("BEGIN").await;
            other.ok(&at("ALTER TABLE @c2 ADD COLUMN w int")).await;
            let sql = at(DELETE);
            let (mine, theirs) = tokio::join!(app(&tab, &sql, only_plan), async {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                let r = other.run_backup(&at("ALTER TABLE @c ADD COLUMN w int"), Choice::Skip).await;
                let end = other.run_backup(if r.is_ok() { "COMMIT" } else { "ROLLBACK" }, Choice::Skip).await;
                r.and(end)
            });
            if let Err(e) = theirs {
                bad.push(format!("{how}, only planning {only_plan}: the migration failed: {:?} {}", e.code, e.message));
            }
            if let Err(e) = mine {
                bad.push(format!("{how}, only planning {only_plan}: the app failed: {:?} {}", e.code, e.message));
            }
            other.ok(&format!("DROP SCHEMA {schema} CASCADE")).await;
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// MySQL: nobody can hold one table for a change and then wait for another (DDL commits, a second
/// `LOCK TABLES` lets go of the first), so the same order is tried with two: one holds `c2`, the
/// app waits for it, another changes `c` and must not wait for the app.
#[tokio::test(flavor = "multi_thread")]
async fn waiting_for_a_table_holds_no_other_mysql() {
    own_db(DbKind::Mysql, "waiting_for_a_table_holds_no_other_mysql", async |env, id, _| {
        let (holder, other) = (env.tab(id).await, env.tab(id).await);
        for s in tables() {
            other.ok(&s.replace('@', "")).await;
        }
        for (n, only_plan) in [true, false].into_iter().enumerate() {
            let tab = env.tab(id).await;
            holder.ok("LOCK TABLES c2 WRITE").await;
            other.ok("SET lock_wait_timeout = 1").await;
            let (mine, theirs) = tokio::join!(app(&tab, "DELETE FROM p WHERE id = 1", only_plan), async {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                let r = other.run_backup(&format!("ALTER TABLE c ADD COLUMN w{n} int"), Choice::Skip).await;
                holder.ok("UNLOCK TABLES").await;
                r
            });
            theirs.unwrap_or_else(|e| panic!("only planning {only_plan}: the app held c: {:?} {}", e.code, e.message));
            // The snapshot may be older than that ALTER: MySQL then refuses the read (1412), and
            // nothing was run.
            if let Err(e) = mine {
                assert!(!only_plan && e.message.contains("Table definition has changed"), "only planning {only_plan}: {:?} {}", e.code, e.message);
            }
        }
    })
    .await;
}

/// How long a batch waits for a table somebody holds: the limit is waited for once, the statement
/// isn't sent again, and what comes after it isn't asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_timeout_is_waited_for_once() {
    for (kind, set, code) in [(DbKind::Postgres, "SET lock_timeout = '1s'", "55P03"), (DbKind::Postgres, "SET statement_timeout = '1s'", "57014"), (DbKind::Mysql, "SET lock_wait_timeout = 1", "1205")] {
        own_db(kind, "a_lock_timeout_is_waited_for_once", async |env, id, _| {
            let (holder, tab) = (env.tab(id).await, env.tab(id).await);
            for s in tables() {
                holder.ok(&s.replace('@', "")).await;
            }
            tab.ok(set).await;
            let pg = kind == DbKind::Postgres;
            if pg {
                holder.ok("BEGIN").await;
            }
            holder.ok(if pg { "LOCK TABLE p" } else { "LOCK TABLES p WRITE" }).await;
            let conn = env.state.session_entry(&tab.sid).await.unwrap().0.relational().unwrap().clone();
            // The first chunk has the one that waits; 100 go in one.
            let sqls: Vec<String> = (0..150).map(|i| if i == 1 { "SELECT count(*) FROM p".to_owned() } else { format!("SELECT {i}") }).collect();
            let started = std::time::Instant::now();
            let r = conn.text_rows_many(&sqls).await;
            assert!(started.elapsed() < Duration::from_millis(1900), "{kind:?} {set}: {:?}", started.elapsed());
            assert!(r.len() < sqls.len(), "{kind:?} {set}");
            assert!(r[0].is_ok() && r[1].as_ref().is_err_and(|e| e.code.as_deref().is_some_and(|c| c.starts_with(code))), "{kind:?} {set}: {:?}", r[1]);
            // The whole plan: a few queries of their own wait once each (1.15.0: two, now three;
            // seven when each was asked again).
            let started = std::time::Instant::now();
            let _ = app(&tab, "UPDATE p SET v = 1 WHERE id = 1", true).await;
            // (With DBC_COMPARE_LOOKUPS the old way is asked too, and waits as well.)
            let most = if std::env::var_os("DBC_COMPARE_LOOKUPS").is_some() { 5900 } else { 3900 };
            assert!(started.elapsed() < Duration::from_millis(most), "{kind:?} {set}: planned after {:?}", started.elapsed());
            holder.ok(if pg { "ROLLBACK" } else { "UNLOCK TABLES" }).await;
            assert_eq!(tab.rows("SELECT count(*) FROM p").await, [["2"]]);
        })
        .await;
    }
}
