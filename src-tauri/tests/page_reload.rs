//! The page was loaded again while its sessions were open: they are stopped, rolled back and
//! closed; a job of its own goes on.

mod backup_common;

use std::time::{Duration, Instant};

use backup_common::own_db;
use db_client_lib::backup::before::Choice;
use db_client_lib::drivers::DbKind;

async fn reloaded(kind: DbKind, name: &str) {
    own_db(kind, name, async |env, id, _| {
        let t = env.tab(id).await;
        t.ok("CREATE TABLE win_p (id INT PRIMARY KEY, v INT)").await;
        t.ok("INSERT INTO win_p VALUES (1, 0), (2, 0)").await;
        t.ok("BEGIN").await;
        t.ok("UPDATE win_p SET v = 1 WHERE id = 1").await;
        // A job has a connection of its own.
        let job = env.state.open_dedicated(id, None).await.unwrap();

        let busy = env.tab(id).await;
        let slow = match kind {
            DbKind::Postgres => "SELECT pg_sleep(30)",
            DbKind::Mysql => "SELECT count(*) FROM information_schema.columns a, information_schema.columns b, information_schema.columns c WHERE sleep(0.01) = 0",
            _ => "WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s) SELECT count(*) FROM s",
        };
        let started = Instant::now();
        let open = tokio::join!(busy.run_backup(slow, Choice::Skip), async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            env.state.page_started().await
        });
        assert!(started.elapsed() < Duration::from_secs(8), "{kind:?}: {:?}", started.elapsed());
        assert!(open.0.is_err(), "{kind:?}: the running statement was stopped");
        assert_eq!(open.1, 1, "{kind:?}");
        for sid in [&t.sid, &busy.sid] {
            assert_eq!(env.state.session_entry(sid).await.err().and_then(|e| e.code).as_deref(), Some("SESSION_NOT_FOUND"));
        }

        // Nothing locked, nothing kept; the job's connection works on.
        let job = job.relational().unwrap();
        job.execute("UPDATE win_p SET v = v + 10 WHERE id = 1", 1).await.unwrap();
        let new = env.tab(id).await;
        assert_eq!(new.rows("SELECT v FROM win_p ORDER BY id").await, [["10"], ["0"]]);
        assert_eq!(env.state.page_started().await, 0, "{kind:?}: nothing was open");
        job.close().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn postgres() {
    reloaded(DbKind::Postgres, "page_reload_pg").await;
}

#[tokio::test]
async fn mysql() {
    reloaded(DbKind::Mysql, "page_reload_mysql").await;
}

#[tokio::test]
async fn sqlite() {
    reloaded(DbKind::Sqlite, "page_reload_sqlite").await;
}
