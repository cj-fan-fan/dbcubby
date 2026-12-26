//! Safety net performance (1.12.0, docs/performance.md): a backup before a change on a 10 MB table,
//! a snapshot of a ~200 MB PostgreSQL database (time and peak memory), and how quick other
//! queries stay while a snapshot runs. Ignored by default; run in release with `TEST_PG_URL`:
//!
//! ```sh
//! TEST_PG_URL=… cargo test --release --test backup_perf -- --ignored --nocapture --test-threads 1
//! ```
//! Tables are named `n112_perf_<random>` and dropped at the end.

#![cfg(unix)]

mod backup_common;

use std::time::Instant;

use backup_common::*;
use db_client_lib::backup::before::Choice;

fn max_rss_mib() -> f64 {
    // SAFETY: getrusage only writes into the struct it is given.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    ru.ru_maxrss as f64 / (1024.0 * 1024.0) // bytes on macOS
}

async fn fill(tab: &Tab<'_>, t: &str, rows: u64) {
    tab.ok(&format!("CREATE TABLE {t} (id bigint PRIMARY KEY, name text, email text, amount numeric(12,2), at timestamptz, note text)")).await;
    tab.ok(&format!(
        "INSERT INTO {t} SELECT i, 'name ' || i, 'user' || i || '@example.com', i * 1.25, now() - i * interval '1 minute', md5(i::text) || md5((i * 7)::text) FROM generate_series(1, {rows}) i"
    ))
    .await;
    tab.ok(&format!("ANALYZE {t}")).await;
}

async fn size_mb(tab: &Tab<'_>, t: &str) -> f64 {
    let r = tab.rows(&format!("SELECT pg_total_relation_size('{t}')")).await;
    r[0][0].parse::<f64>().unwrap() / 1_048_576.0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn perf_before_change_10mb() {
    let Some((cfg, pw)) = pg_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let tab = env.tab(&id).await;
    let t = format!("n112_perf_{}", short());
    fill(&tab, &t, 70_000).await;
    let mb = size_mb(&tab, &t).await;
    let mut times = Vec::new();
    for _ in 0..5 {
        let start = Instant::now();
        // The backup of the whole table, then the statement (rolled back so the next run has rows).
        tab.ok("BEGIN").await;
        let before = env.list(&id).len();
        tab.run_backup(&format!("DELETE FROM {t}"), Choice::Auto).await.unwrap();
        let took = start.elapsed().as_secs_f64();
        tab.ok("ROLLBACK").await;
        assert_eq!(env.list(&id).len(), before + 1, "a backup was written");
        times.push(took);
        // Same content next time would be deduplicated: change one row.
        tab.ok(&format!("UPDATE {t} SET note = note || 'x' WHERE id = 1")).await;
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    eprintln!("PERF before-change: table {mb:.1} MB, DELETE with backup: median {:.2} s (min {:.2}, max {:.2})", times[2], times[0], times[4]);
    tab.ok(&format!("DROP TABLE {t}")).await;
    assert!(times[2] < 2.0, "should be under 2 s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn perf_snapshot_200mb() {
    let Some((cfg, pw)) = pg_from_env() else { return };
    let env = Env::new();
    // Big enough for a full snapshot of the whole test database.
    let mut s = env.state.settings.get();
    s.backup.max_snapshot_mb = 2048;
    env.state.settings.set(s).unwrap();
    let id = env.add(cfg, pw).await;
    let tab = env.tab(&id).await;
    let t = format!("n112_perf_{}", short());
    fill(&tab, &t, 1_400_000).await;
    let mb = size_mb(&tab, &t).await;
    let db_mb: f64 = tab.rows("SELECT pg_database_size(current_database())").await[0][0].parse::<f64>().unwrap() / 1_048_576.0;
    let rss_before = max_rss_mib();

    // Other queries on another session while the snapshot runs.
    let sid = env.state.open_session(&id, None).await.unwrap();
    let state = &env.state;
    let start = Instant::now();
    let snap = db_client_lib::commands::backup::backup_snapshot_now_in(state, &id);
    let probe = async {
        let mut lat = Vec::new();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        for _ in 0..40 {
            let q = Instant::now();
            db_client_lib::commands::query::execute_with(state, &sid, "SELECT count(*) FROM pg_class".into(), None, None, false, None, Choice::Auto).await.unwrap();
            lat.push(q.elapsed().as_secs_f64() * 1000.0);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        lat
    };
    let (e, mut lat) = tokio::join!(snap, probe);
    let e = e.unwrap();
    let took = start.elapsed().as_secs_f64();
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let file_mb = e.size as f64 / 1_048_576.0;
    eprintln!(
        "PERF snapshot: table {mb:.0} MB (database {db_mb:.0} MB), {took:.1} s, file {file_mb:.1} MB, peak RSS {:.0} MiB (before {rss_before:.0} MiB); \
         queries during it: median {:.1} ms, p90 {:.1} ms, max {:.1} ms",
        max_rss_mib(),
        lat[lat.len() / 2],
        lat[lat.len() * 9 / 10],
        lat[lat.len() - 1]
    );
    assert!(e.tables.iter().any(|x| x.name == t && x.rows == 1_400_000));
    tab.ok(&format!("DROP TABLE {t}")).await;
}
