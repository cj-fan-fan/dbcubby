//! Execution plans against real databases, through the commands the UI calls
//! (`commands::explain::*_in`):
//!
//! - a table of 30,000 rows is planned with a condition: a full scan, reported with an index
//!   hint on the condition's column; after the index is built, the plan uses it and the hint
//!   is gone;
//! - ANALYZE of UPDATE and DELETE reports what it changed and leaves the data as it was;
//!   inside the user's own transaction it goes behind a savepoint and keeps the transaction
//!   and its earlier work;
//! - MySQL refuses ANALYZE of a write to a MyISAM table;
//! - a running ANALYZE can be stopped, and stops by itself at its time limit;
//! - production connections refuse ANALYZE of a write without the second confirmation;
//! - plans go into the query history, marked EXPLAIN / ANALYZE.
//!
//! SQLite always runs (on a copy of `examples/sample.sqlite`). PostgreSQL runs with
//! `TEST_PG_URL`, MySQL with `TEST_MYSQL_URL`, MongoDB with `TEST_MONGO_URL`. Tables are named
//! `explain_test_<random>`, the MongoDB database `dbclient_explain_<random>`; all are dropped at
//! the end, also when an assertion fails.

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt;

use db_client_lib::commands::explain::{explain_in, mongo_explain_in, ExplainOutcome};
use db_client_lib::commands::query::{cancel_in, execute_in};
use db_client_lib::drivers::mongodb::split_uri_password;
use db_client_lib::drivers::{AnyConnection, DbKind, TxStatus};
use db_client_lib::error::{DbError, DbResult};
use db_client_lib::explain::{ExplainMode, IssueKind, NodeKind, Plan};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::{History, HistoryQuery};
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::value::Cell;

use ExplainMode::{Analyze, Estimate};

// ---------------------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------------------

struct Env {
    state: AppState,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn env() -> Env {
    let dir = std::env::temp_dir().join(format!("dbclient-explain-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = ConfigStore::load(&dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts {
        read_only: vec![],
        app_file: dir.join("known_hosts"),
    }));
    let settings = Settings::load(&dir);
    let history = History::open(&dir, settings.clone()).unwrap();
    let favorites = Favorites::load(&dir);
    Env {
        state: AppState::new(store, secrets, ssh, history, favorites, settings),
        dir,
    }
}

fn config(kind: DbKind) -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: format!("{kind:?} explain test"),
        kind,
        color: None,
        environment: Environment::Test,
        host: None,
        port: None,
        user: None,
        database: None,
        ssl_mode: Some(SslMode::Disable),
        save_password: false,
        show_system_databases: false,
        file_path: None,
        uri: None,
        auth_source: None,
        key_separator: None,
        ssh: None,
        tls: None,
        connect_timeout_secs: None,
        manual_commit: None,
        transaction_pool: None,
        redis: None,
    }
}

fn pg_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_PG_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let parsed: tokio_postgres::Config = url.parse().expect("TEST_PG_URL");
    let mut cfg = config(DbKind::Postgres);
    cfg.host = Some(match parsed.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(h)) => h.clone(),
        _ => "localhost".into(),
    });
    cfg.port = parsed.get_ports().first().copied();
    cfg.user = parsed.get_user().map(str::to_owned);
    cfg.database = parsed.get_dbname().map(str::to_owned);
    cfg.ssl_mode = Some(SslMode::Prefer);
    let pw = parsed
        .get_password()
        .map(|p| String::from_utf8_lossy(p).into_owned());
    Some((cfg, pw))
}

fn mysql_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_MYSQL_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let (base, query) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect("TEST_MYSQL_URL");
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some(opts.db_name().unwrap_or("dbclient").to_owned());
    if query.contains("ssl=require") {
        cfg.ssl_mode = Some(SslMode::Require);
    }
    Some((cfg, opts.pass().map(str::to_owned)))
}

fn mongo_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_MONGO_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let (uri, password) = split_uri_password(&url);
    let mut cfg = config(DbKind::Mongodb);
    cfg.uri = Some(uri);
    Some((cfg, password))
}

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

/// Runs `body`, then `cleanup` even when `body` panicked.
async fn with_cleanup<F, C>(body: F, cleanup: C)
where
    F: std::future::Future<Output = ()>,
    C: std::future::Future<Output = ()>,
{
    let result = AssertUnwindSafe(body).catch_unwind().await;
    cleanup.await;
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}

/// A saved connection and a tab session on it.
async fn open(env: &Env, cfg: ConnectionConfig, pw: Option<String>) -> (String, String) {
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    let sid = env.state.open_session(&id, None).await.unwrap();
    (id, sid)
}

struct Tab<'a> {
    env: &'a Env,
    sid: String,
}

impl Tab<'_> {
    async fn sql(&self, sql: &str) -> Vec<Vec<Cell>> {
        let out = execute_in(
            &self.env.state,
            &self.sid,
            sql.to_owned(),
            None,
            false,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
        out.results
            .into_iter()
            .next()
            .map(|r| r.rows)
            .unwrap_or_default()
    }

    async fn value(&self, sql: &str) -> String {
        match self.sql(sql).await.first().and_then(|r| r.first().cloned()) {
            Some(Cell::Text(t)) => t,
            other => format!("{other:?}"),
        }
    }

    async fn try_explain(
        &self,
        sql: &str,
        mode: ExplainMode,
        timeout_ms: Option<u64>,
        allow_prod_write: bool,
    ) -> DbResult<ExplainOutcome> {
        explain_in(
            &self.env.state,
            &self.sid,
            sql.to_owned(),
            mode,
            timeout_ms,
            allow_prod_write,
            None,
        )
        .await
    }

    async fn explain(&self, sql: &str, mode: ExplainMode) -> Plan {
        let out = self
            .try_explain(sql, mode, None, false)
            .await
            .unwrap_or_else(|e| panic!("explain {sql}: {e} {:?}", e.hint));
        out.plan
    }

    async fn tx(&self) -> TxStatus {
        match self.env.state.session(&self.sid).await.unwrap() {
            AnyConnection::Relational(r) => r.tx_status(),
            _ => TxStatus::Idle,
        }
    }

    async fn cancel(&self) -> bool {
        cancel_in(&self.env.state, &self.sid).await.unwrap_or(false)
    }
}

fn full_scan_of<'a>(plan: &'a Plan, table: &str) -> Option<&'a db_client_lib::explain::PlanNode> {
    plan.nodes
        .iter()
        .find(|n| n.kind == NodeKind::FullScan && n.relation.as_deref() == Some(table))
}

fn index_hint(plan: &Plan, table: &str) -> Option<Vec<String>> {
    plan.issues
        .iter()
        .filter_map(|i| i.index.as_ref())
        .find(|ix| ix.table == table)
        .map(|ix| ix.columns.clone())
}

/// The number in a title: "全表扫描 t（约 28,767 行）" → 28767.
fn number_in(title: &str) -> f64 {
    let after = title.rsplit('（').next().unwrap_or(title);
    let digits: String = after
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(|c| *c != ',')
        .collect();
    digits.parse().unwrap_or(0.0)
}

/// Full scan of about 30,000 rows with an index hint on `hint`, before the index exists.
fn assert_scan_with_hint(plan: &Plan, table: &str, hint: &[&str]) {
    assert!(
        full_scan_of(plan, table).is_some(),
        "full scan of {table}: {:#?}",
        plan.nodes
            .iter()
            .map(|n| (&n.op, &n.relation))
            .collect::<Vec<_>>()
    );
    let issue = plan
        .issues
        .iter()
        .find(|i| i.kind == IssueKind::FullScan)
        .unwrap_or_else(|| panic!("no full-scan issue: {:?}", plan.issues));
    // Exact, or the database's estimate (InnoDB samples).
    let n = number_in(&issue.title);
    assert!((25_000.0..=35_000.0).contains(&n), "{}", issue.title);
    assert_eq!(
        index_hint(plan, table),
        Some(hint.iter().map(|c| c.to_string()).collect()),
        "{:?}",
        plan.issues
    );
    assert!(issue.advice.as_deref().unwrap_or("").contains("可能有帮助"));
    assert!(plan.summary.full_scans.iter().any(|t| t.ends_with(table)));
}

fn assert_index_used(plan: &Plan, table: &str, index: &str) {
    assert!(
        full_scan_of(plan, table).is_none(),
        "still a full scan: {:?}",
        plan.nodes.iter().map(|n| &n.op).collect::<Vec<_>>()
    );
    assert!(
        plan.summary.indexes.iter().any(|i| i == index),
        "indexes {:?}",
        plan.summary.indexes
    );
    assert!(
        !plan.issues.iter().any(|i| i.kind == IssueKind::FullScan),
        "{:?}",
        plan.issues
    );
    assert!(index_hint(plan, table).is_none());
}

fn assert_rolled_back(plan: &Plan, affected: u64) {
    let ex = plan.executed.as_ref().expect("executed");
    assert!(ex.writes && ex.rolled_back && !ex.in_user_tx, "{ex:?}");
    assert_eq!(ex.affected, Some(affected), "{ex:?} {:?}", plan.notes);
}

async fn history_tags(env: &Env) -> Vec<(String, Option<String>)> {
    tokio::time::sleep(Duration::from_millis(300)).await;
    env.state
        .history
        .list(&HistoryQuery {
            limit: Some(1000),
            ..Default::default()
        })
        .unwrap()
        .into_iter()
        .map(|e| (e.statement, e.plan))
        .collect()
}

/// Starts `fut` (an ANALYZE that would run for seconds), stops it, and checks it ended
/// quickly with an error and left no transaction open.
async fn stop_running(
    tab: &Tab<'_>,
    fut: impl std::future::Future<Output = DbResult<ExplainOutcome>>,
) {
    stop_running_with(tab, fut, false).await;
}

/// [`stop_running`]; `partial`: the database answers with what ran before the stop (MySQL).
async fn stop_running_with(
    tab: &Tab<'_>,
    fut: impl std::future::Future<Output = DbResult<ExplainOutcome>>,
    partial: bool,
) {
    let started = Instant::now();
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(600)).await;
        tab.cancel().await
    };
    let (r, stopped) = tokio::join!(fut, cancel);
    assert!(
        stopped,
        "nothing was running to stop after {:?}: {:?}",
        started.elapsed(),
        r.as_ref().map(|o| &o.plan.raw)
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "took {:?}",
        started.elapsed()
    );
    if partial {
        let p = r
            .unwrap_or_else(|e| panic!("partial plan expected: {e}"))
            .plan;
        assert!(
            p.stopped && p.notes[0].contains("手动停止"),
            "{:?}",
            p.notes
        );
    } else {
        let e: DbError = r.map(|o| o.plan.raw).expect_err("stopped");
        assert_ne!(e.code.as_deref(), Some("ROLLBACK_FAILED"), "{e}");
    }
    assert_eq!(tab.tx().await, TxStatus::Idle, "rolled back");
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn postgres_plans() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let env = env();
    let mut prod = cfg.clone();
    prod.name = "pg explain prod".into();
    prod.environment = Environment::Prod;
    let (_, sid) = open(&env, cfg, pw.clone()).await;
    let tab = Tab { env: &env, sid };
    let t = format!("explain_test_{}", suffix());
    let body = async {
        tab.sql(&format!(
            "CREATE TABLE {t} AS SELECT g AS id, g % 100 AS grp, md5(g::text) AS code FROM generate_series(1, 30000) g"
        ))
        .await;
        tab.sql(&format!("ANALYZE {t}")).await;
        let q = format!("SELECT * FROM {t} WHERE grp = 7");

        // Estimate: a full scan of 30,000 rows (the catalog's count), index hint on grp.
        let p = tab.explain(&q, Estimate).await;
        assert_eq!(p.mode, Estimate);
        assert!(
            p.explain_sql
                .starts_with("EXPLAIN (FORMAT JSON, VERBOSE, SETTINGS)"),
            "{}",
            p.explain_sql
        );
        assert!(p.nodes.iter().all(|n| n.act_rows.is_none()));
        assert_scan_with_hint(&p, &t, &["grp"]);

        // ANALYZE of a SELECT: actual rows, buffers, the filter's dropped rows.
        let p = tab.explain(&q, Analyze).await;
        let scan = full_scan_of(&p, &t).unwrap();
        assert_eq!(scan.total_act_rows(), Some(300.0));
        assert_eq!(scan.removed_rows, Some(29_700.0));
        assert!(scan.buffers.is_some());
        assert!(p.summary.total_ms.is_some() && p.summary.planning_ms.is_some());
        assert_scan_with_hint(&p, &t, &["grp"]);
        let ex = p.executed.as_ref().unwrap();
        assert!(!ex.writes && ex.rolled_back);

        // The index: used, no hint any more.
        tab.sql(&format!("CREATE INDEX {t}_grp ON {t} (grp)")).await;
        tab.sql(&format!("ANALYZE {t}")).await;
        let p = tab.explain(&q, Estimate).await;
        assert_index_used(&p, &t, &format!("{t}_grp"));

        // UPDATE and DELETE run and are undone.
        let p = tab
            .explain(
                &format!("UPDATE {t} SET code = 'changed' WHERE grp = 3"),
                Analyze,
            )
            .await;
        assert_rolled_back(&p, 300);
        assert!(p.nodes.iter().any(|n| n.kind == NodeKind::Modify));
        assert_eq!(
            tab.value(&format!("SELECT count(*) FROM {t} WHERE code = 'changed'"))
                .await,
            "0"
        );
        let p = tab
            .explain(&format!("DELETE FROM {t} WHERE grp < 50"), Analyze)
            .await;
        assert_rolled_back(&p, 15_000);
        assert_eq!(
            tab.value(&format!("SELECT count(*) FROM {t}")).await,
            "30000"
        );
        assert_eq!(tab.tx().await, TxStatus::Idle);

        // In the user's transaction: behind a savepoint; the transaction and its insert stay.
        tab.sql("BEGIN").await;
        tab.sql(&format!("INSERT INTO {t} VALUES (0, 0, 'mine')"))
            .await;
        let out = tab
            .try_explain(&format!("DELETE FROM {t}"), Analyze, None, false)
            .await
            .unwrap();
        let ex = out.plan.executed.as_ref().unwrap();
        assert!(ex.in_user_tx && ex.rolled_back, "{ex:?}");
        assert_eq!(ex.affected, Some(30_001));
        assert_eq!(out.tx.status, TxStatus::Active);
        assert_eq!(
            tab.value(&format!("SELECT count(*) FROM {t}")).await,
            "30001"
        );
        // An error in the plan does not abort the user's transaction either.
        assert!(tab
            .try_explain("SELECT * FROM no_such_table_xyz", Estimate, None, false)
            .await
            .is_err());
        assert_eq!(tab.tx().await, TxStatus::Active);
        assert_eq!(
            tab.value(&format!("SELECT code FROM {t} WHERE id = 0"))
                .await,
            "mine"
        );
        tab.sql("ROLLBACK").await;
        assert_eq!(
            tab.value(&format!("SELECT count(*) FROM {t}")).await,
            "30000"
        );

        // Stopping a running ANALYZE, and its time limit.
        stop_running(
            &tab,
            tab.try_explain("SELECT pg_sleep(5)", Analyze, None, false),
        )
        .await;
        let started = Instant::now();
        let e = tab
            .try_explain("SELECT pg_sleep(5)", Analyze, Some(500), false)
            .await
            .map(|o| o.plan.raw)
            .expect_err("time limit");
        assert_eq!(e.code.as_deref(), Some("EXPLAIN_TIMEOUT"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(tab.tx().await, TxStatus::Idle);
        assert_eq!(tab.value("SELECT 1").await, "1");

        // Production: a write needs the second confirmation.
        let (_, psid) = open(&env, prod.clone(), pw.clone()).await;
        let ptab = Tab {
            env: &env,
            sid: psid,
        };
        let upd = format!("UPDATE {t} SET code = 'p' WHERE id = 1");
        let e = ptab
            .try_explain(&upd, Analyze, None, false)
            .await
            .map(|o| o.plan.raw)
            .expect_err("refused");
        assert_eq!(e.code.as_deref(), Some("EXPLAIN_PROD_WRITE"));
        assert!(ptab.try_explain(&upd, Estimate, None, false).await.is_ok());
        assert!(
            ptab.try_explain(&q, Analyze, None, false).await.is_ok(),
            "reads need no second confirmation"
        );
        let p = ptab
            .try_explain(&upd, Analyze, None, true)
            .await
            .unwrap()
            .plan;
        assert_rolled_back(&p, 1);
        assert_eq!(
            tab.value(&format!("SELECT code FROM {t} WHERE id = 1"))
                .await,
            tab.value("SELECT md5('1')").await
        );

        // History: marked.
        let h = history_tags(&env).await;
        assert!(
            h.iter()
                .any(|(s, p)| *s == q && p.as_deref() == Some("EXPLAIN")),
            "{h:?}"
        );
        assert!(h
            .iter()
            .any(|(s, p)| s.starts_with("UPDATE") && p.as_deref() == Some("ANALYZE")));
        assert!(h.iter().any(|(s, p)| s == "BEGIN" && p.is_none()));
    };
    let cleanup = async {
        let _ = execute_in(&env.state, &tab.sid, "ROLLBACK".into(), None, false, None).await;
        let _ = execute_in(
            &env.state,
            &tab.sid,
            format!("DROP TABLE IF EXISTS {t}"),
            None,
            false,
            None,
        )
        .await;
    };
    with_cleanup(body, cleanup).await;
}

// ---------------------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mysql_plans() {
    let Some((cfg, pw)) = mysql_from_env() else {
        eprintln!("TEST_MYSQL_URL not set; skipping");
        return;
    };
    let env = env();
    let (_, sid) = open(&env, cfg, pw).await;
    let tab = Tab { env: &env, sid };
    let s = suffix();
    let t = format!("explain_test_{s}");
    let m = format!("explain_test_{s}_myisam");
    let body = async {
        tab.sql(&format!("CREATE TABLE {t} (id INT PRIMARY KEY, grp INT NOT NULL, code VARCHAR(40)) ENGINE=InnoDB")).await;
        tab.sql("SET SESSION cte_max_recursion_depth = 100000")
            .await;
        tab.sql(&format!(
            "INSERT INTO {t} (id, grp, code) WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 30000) \
             SELECT n, n % 100, md5(n) FROM seq"
        ))
        .await;
        tab.sql(&format!("ANALYZE TABLE {t}")).await;
        let q = format!("SELECT * FROM {t} WHERE grp = 7");

        let p = tab.explain(&q, Estimate).await;
        assert_eq!(p.format, db_client_lib::explain::PlanFormat::MysqlJson);
        assert_scan_with_hint(&p, &t, &["grp"]);
        let scan = full_scan_of(&p, &t).unwrap();
        assert_eq!(scan.op, "type=ALL");
        assert_eq!(scan.schema.as_deref(), Some("dbclient"));

        let p = tab.explain(&q, Analyze).await;
        assert_eq!(p.format, db_client_lib::explain::PlanFormat::MysqlJson2);
        let scan = full_scan_of(&p, &t).unwrap();
        assert_eq!(scan.total_act_rows(), Some(30_000.0));
        let filter = &p.nodes[scan.parent.unwrap()];
        assert_eq!(
            (filter.kind, filter.total_act_rows()),
            (NodeKind::Filter, Some(300.0))
        );
        assert_scan_with_hint(&p, &t, &["grp"]);

        tab.sql(&format!("CREATE INDEX {t}_grp ON {t} (grp)")).await;
        tab.sql(&format!("ANALYZE TABLE {t}")).await;
        assert_index_used(&tab.explain(&q, Estimate).await, &t, &format!("{t}_grp"));
        assert_index_used(&tab.explain(&q, Analyze).await, &t, &format!("{t}_grp"));

        // Single-table UPDATE / DELETE: MySQL cannot measure them node by node; the statement
        // is run in the transaction, measured, rolled back.
        let p = tab
            .explain(
                &format!("UPDATE {t} SET code = 'changed' WHERE grp = 3"),
                Analyze,
            )
            .await;
        assert_rolled_back(&p, 300);
        assert!(p.summary.total_ms.is_some());
        assert!(p.notes.iter().any(|n| n.contains("回滚")), "{:?}", p.notes);
        assert_eq!(
            tab.value(&format!("SELECT count(*) FROM {t} WHERE code = 'changed'"))
                .await,
            "0"
        );
        let p = tab
            .explain(&format!("DELETE FROM {t} WHERE grp < 50"), Analyze)
            .await;
        assert_rolled_back(&p, 15_000);
        assert_eq!(
            tab.value(&format!("SELECT count(*) FROM {t}")).await,
            "30000"
        );
        // A multi-table UPDATE is measured node by node.
        let p = tab
            .explain(
                &format!(
                    "UPDATE {t} a JOIN {t} b ON b.id = a.id + 1 SET a.code = 'x' WHERE a.grp = 5"
                ),
                Analyze,
            )
            .await;
        assert_eq!(p.format, db_client_lib::explain::PlanFormat::MysqlJson2);
        assert!(p.executed.as_ref().unwrap().rolled_back);
        assert_eq!(
            tab.value(&format!("SELECT count(*) FROM {t} WHERE code = 'x'"))
                .await,
            "0"
        );
        assert_eq!(tab.tx().await, TxStatus::Idle);

        // In the user's transaction.
        tab.sql("START TRANSACTION").await;
        tab.sql(&format!("INSERT INTO {t} VALUES (0, 0, 'mine')"))
            .await;
        let out = tab
            .try_explain(
                &format!("DELETE FROM {t} WHERE grp = 0"),
                Analyze,
                None,
                false,
            )
            .await
            .unwrap();
        let ex = out.plan.executed.as_ref().unwrap();
        assert!(ex.in_user_tx && ex.rolled_back, "{ex:?}");
        assert_eq!(ex.affected, Some(301));
        assert_eq!(out.tx.status, TxStatus::Active);
        assert_eq!(
            tab.value(&format!("SELECT code FROM {t} WHERE id = 0"))
                .await,
            "mine"
        );
        tab.sql("ROLLBACK").await;

        // MyISAM: no transactions, so no ANALYZE of writes; the estimate still works.
        tab.sql(&format!(
            "CREATE TABLE {m} (id INT PRIMARY KEY, v INT) ENGINE=MyISAM"
        ))
        .await;
        tab.sql(&format!("INSERT INTO {m} VALUES (1, 1), (2, 2)"))
            .await;
        let upd = format!("UPDATE {m} SET v = 9");
        let e = tab
            .try_explain(&upd, Analyze, None, false)
            .await
            .map(|o| o.plan.raw)
            .expect_err("MyISAM refused");
        assert_eq!(e.code.as_deref(), Some("EXPLAIN_NON_TRANSACTIONAL"), "{e}");
        assert!(
            e.message.contains(&m) && e.message.contains("MyISAM"),
            "{e}"
        );
        assert!(tab.try_explain(&upd, Estimate, None, false).await.is_ok());
        assert!(
            tab.try_explain(&format!("SELECT * FROM {m}"), Analyze, None, false)
                .await
                .is_ok(),
            "reads are fine"
        );
        assert_eq!(tab.value(&format!("SELECT sum(v) FROM {m}")).await, "3");

        // Stop and time limit.
        // (A bare SELECT SLEEP(5) is evaluated before execution and a killed SLEEP just
        // returns 1; count(SLEEP()) becomes count(*). Sleep per row in the condition: 15 s.)
        let slow = format!("SELECT count(*) FROM {t} WHERE grp < 5 AND SLEEP(0.01) = 0");
        // MySQL answers a stopped EXPLAIN ANALYZE with the statistics so far.
        stop_running_with(&tab, tab.try_explain(&slow, Analyze, None, false), true).await;
        let started = Instant::now();
        let p = tab
            .try_explain(&slow, Analyze, Some(500), false)
            .await
            .unwrap()
            .plan;
        assert!(
            p.stopped && p.notes[0].contains("时间限制"),
            "{:?}",
            p.notes
        );
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(tab.tx().await, TxStatus::Idle);
        assert_eq!(
            tab.value("SELECT @@session.explain_json_format_version")
                .await,
            "1",
            "the session's format is put back"
        );

        let h = history_tags(&env).await;
        assert!(
            h.iter()
                .any(|(s, p)| *s == q && p.as_deref() == Some("ANALYZE")),
            "{h:?}"
        );
    };
    let cleanup = async {
        let _ = execute_in(&env.state, &tab.sid, "ROLLBACK".into(), None, false, None).await;
        let _ = execute_in(
            &env.state,
            &tab.sid,
            format!("DROP TABLE IF EXISTS {t}, {m}"),
            None,
            false,
            None,
        )
        .await;
    };
    with_cleanup(body, cleanup).await;
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn sqlite_plans() {
    let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
    let original = std::fs::read(&sample).unwrap();
    let env = env();
    let db = env.dir.join("sample.sqlite");
    std::fs::copy(&sample, &db).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(db.display().to_string());
    let (_, sid) = open(&env, cfg, None).await;
    let tab = Tab { env: &env, sid };

    tab.sql("CREATE TABLE big (id INTEGER PRIMARY KEY, grp INTEGER NOT NULL, code TEXT)")
        .await;
    tab.sql(
        "INSERT INTO big (id, grp, code) WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 30000) \
         SELECT n, n % 100, hex(n) FROM seq",
    )
    .await;
    let q = "SELECT * FROM big WHERE grp = 7";
    let p = tab.explain(q, Estimate).await;
    assert_eq!(full_scan_of(&p, "big").unwrap().table_rows, Some(30_000.0));
    assert_scan_with_hint(&p, "big", &["grp"]);
    assert!(
        p.bytecode.as_ref().is_some_and(|b| !b.rows.is_empty()),
        "bytecode for the raw view"
    );

    tab.sql("CREATE INDEX big_grp ON big (grp)").await;
    let p = tab.explain(q, Estimate).await;
    assert_index_used(&p, "big", "big_grp");
    assert_eq!(p.nodes[0].kind, NodeKind::IndexScan);

    // A join of the sample with aliases: real table names.
    let p = tab.explain("SELECT c.name, count(*) FROM orders o JOIN customers c ON c.id = o.customer_id GROUP BY c.name ORDER BY 2 DESC", Estimate).await;
    assert!(p
        .nodes
        .iter()
        .any(|n| n.relation.as_deref() == Some("orders") && n.alias.as_deref() == Some("o")));
    assert!(p.nodes.iter().any(|n| n.temp_table));

    // ANALYZE: the whole statement measured, undone.
    let p = tab
        .explain("UPDATE big SET code = 'changed' WHERE grp = 3", Analyze)
        .await;
    assert_rolled_back(&p, 300);
    assert!(p.summary.total_ms.is_some());
    assert_eq!(
        tab.value("SELECT count(*) FROM big WHERE code = 'changed'")
            .await,
        "0"
    );
    let p = tab.explain("DELETE FROM big WHERE grp < 50", Analyze).await;
    assert_rolled_back(&p, 15_000);
    assert_eq!(tab.value("SELECT count(*) FROM big").await, "30000");
    assert_eq!(tab.tx().await, TxStatus::Idle);

    tab.sql("DROP TABLE big").await;
    assert!(
        std::fs::read(&sample).unwrap() == original,
        "examples/sample.sqlite was changed"
    );
}

// ---------------------------------------------------------------------------------------
// MongoDB
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mongo_plans() {
    let Some((cfg, pw)) = mongo_from_env() else {
        eprintln!("TEST_MONGO_URL not set; skipping");
        return;
    };
    let env = env();
    let (_, sid) = open(&env, cfg, pw).await;
    let db = format!("dbclient_explain_{}", suffix());
    let AnyConnection::Document(conn) = env.state.session(&sid).await.unwrap() else {
        panic!("not mongo")
    };
    let client = conn.mongo_client().unwrap();
    let state = &env.state;
    let explain = async |stmt: &str, mode: ExplainMode, timeout: Option<u64>| {
        mongo_explain_in(state, &sid, db.clone(), stmt.to_owned(), mode, timeout).await
    };
    let body = async {
        use mongodb::bson::{doc, Document};
        let items = client.database(&db).collection::<Document>("items");
        let docs: Vec<Document> = (1..=30_000)
            .map(|n| doc! {"n": n, "grp": n % 100, "code": format!("c{n}")})
            .collect();
        items.insert_many(docs).await.unwrap();
        client
            .database(&db)
            .collection::<Document>("groups")
            .insert_many((0..100).map(|g| doc! {"_id": g, "name": format!("g{g}")}))
            .await
            .unwrap();

        let q = "db.items.find({grp: 7}).sort({n: -1})";
        let p = explain(q, Estimate, None).await.unwrap();
        assert_eq!(
            full_scan_of(&p, "items").unwrap().table_rows,
            Some(30_000.0)
        );
        assert_scan_with_hint(&p, "items", &["grp", "n"]);
        let p = explain(q, Analyze, None).await.unwrap();
        let scan = full_scan_of(&p, "items").unwrap();
        assert_eq!(
            (scan.docs_examined, scan.act_rows),
            (Some(30_000.0), Some(300.0))
        );
        assert_eq!(p.summary.docs_examined, Some(30_000.0));
        let hint = p.issues.iter().find_map(|i| i.index.as_ref()).unwrap();
        assert_eq!(
            hint.statement.as_deref(),
            Some("db.items.createIndex({ grp: 1, n: -1 })")
        );

        items
            .create_index(mongodb::IndexModel::builder().keys(doc! {"grp": 1}).build())
            .await
            .unwrap();
        let p = explain(q, Analyze, None).await.unwrap();
        assert_index_used(&p, "items", "grp_1");
        assert_eq!(p.summary.docs_examined, Some(300.0));

        // Aggregation with $lookup.
        let p = explain("db.items.aggregate([{$match: {grp: {$lt: 3}}}, {$lookup: {from: 'groups', localField: 'grp', foreignField: '_id', as: 'g'}}])", Analyze, None)
            .await
            .unwrap();
        assert!(
            p.nodes
                .iter()
                .any(|n| n.op == "EQ_LOOKUP" || n.op == "$lookup"),
            "{:?}",
            p.nodes.iter().map(|n| &n.op).collect::<Vec<_>>()
        );
        assert_eq!(p.summary.rows_out, Some(900.0));

        // Writes are not run.
        let e = explain(
            "db.items.aggregate([{$match: {}}, {$out: 'copy'}])",
            Analyze,
            None,
        )
        .await
        .map(|p| p.raw)
        .expect_err("refused");
        assert_eq!(e.code.as_deref(), Some("EXPLAIN_WRITES"));
        assert!(explain(
            "db.items.aggregate([{$match: {}}, {$out: 'copy'}])",
            Estimate,
            None
        )
        .await
        .is_ok());
        assert!(explain("db.items.insertOne({})", Estimate, None)
            .await
            .is_err());

        // Stop and time limit on a slow pipeline (a sub-pipeline per document).
        let slow = "db.items.aggregate([{$lookup: {from: 'items', let: {g: '$code'}, pipeline: [{$match: {$expr: {$eq: ['$code', '$$g']}}}], as: 'same'}}])";
        let started = Instant::now();
        let stop = async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert!(conn.cancel().await.unwrap(), "nothing was running");
        };
        let (r, ()) = tokio::join!(explain(slow, Analyze, None), stop);
        assert_eq!(
            r.map(|p| p.raw).expect_err("stopped").code.as_deref(),
            Some("CANCELLED")
        );
        assert!(started.elapsed() < Duration::from_secs(4));
        let started = Instant::now();
        assert!(explain(slow, Analyze, Some(500)).await.is_err());
        assert!(started.elapsed() < Duration::from_secs(4));
        // Nothing of ours keeps running on the server.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let ops = client
            .database("admin")
            .run_command(doc! {"currentOp": 1, "command.explain": {"$exists": true}, "ns": {"$regex": format!("^{db}")}})
            .await
            .unwrap();
        assert!(
            ops.get_array("inprog").map_or(true, |a| a.is_empty()),
            "{ops:?}"
        );

        let h = history_tags(&env).await;
        assert!(
            h.iter()
                .any(|(s, p)| s == q && p.as_deref() == Some("ANALYZE")),
            "{h:?}"
        );
    };
    let cleanup = async {
        let _ = client.database(&db).drop().await;
    };
    with_cleanup(body, cleanup).await;
}

async fn count_rows(tab: &Tab<'_>, t: &str) -> String {
    match tab.sql(&format!("SELECT count(*) FROM {t}")).await[0][0].clone() {
        Cell::Text(s) => s,
        c => panic!("{c:?}"),
    }
}

/// `EXPLAIN SELECT 1; DELETE …` used to run the DELETE on PostgreSQL and
/// MySQL (also on production connections), because only the first keyword was checked. Now
/// more than one statement is refused before anything is sent, in both modes, and the table
/// keeps its rows.
async fn multi_statement_refused(env: &Env, mut cfg: ConnectionConfig, pw: Option<String>, prod: bool) {
    if prod {
        cfg.environment = Environment::Prod;
    }
    let kind = cfg.kind;
    let label = format!("{kind:?} prod={prod}");
    let (_, sid) = open(env, cfg, pw).await;
    let tab = Tab { env, sid: sid.clone() };
    let t = format!("n19_explain_{}", suffix());
    tab.sql(&format!("CREATE TABLE {t} (id int)")).await;
    let body = async {
        tab.sql(&format!("INSERT INTO {t} VALUES (1),(2),(3)")).await;
        for sql in [
            format!("SELECT 1; DELETE FROM {t}"),
            format!("SELECT 1;\nDELETE FROM {t};"),
            format!("SELECT * FROM {t} WHERE id = 1; DELETE FROM {t} WHERE id = 2"),
            format!("DELETE FROM {t} WHERE id = 3; SELECT 1"),
        ] {
            for mode in [Estimate, Analyze] {
                let e = explain_in(&env.state, &sid, sql.clone(), mode, Some(10_000), false, None)
                    .await
                    .err()
                    .unwrap_or_else(|| panic!("{label} {mode:?} {sql:?} should be refused"));
                assert_eq!(e.code.as_deref(), Some("EXPLAIN_MULTI"), "{label} {sql:?}: {}", e.message);
                assert_eq!(count_rows(&tab, &t).await, "3", "{label} {mode:?} {sql:?} changed the table");
            }
        }
        // One statement still works.
        explain_in(&env.state, &sid, format!("SELECT * FROM {t};"), Estimate, Some(10_000), false, None)
            .await
            .unwrap_or_else(|e| panic!("{label}: {}", e.message));

        // Quotes read another way by the session (MySQL NO_BACKSLASH_ESCAPES
        // / ANSI_QUOTES, PostgreSQL standard_conforming_strings), and executable comments.
        let mut tricky = vec![
            format!("SELECT 'a\\'; DELETE FROM {t}; -- '"),
            format!("SELECT 1 AS \"a\\\"; DELETE FROM {t}; -- \""),
        ];
        // `/*! … */` is a plain comment outside MySQL.
        if kind == DbKind::Mysql {
            tricky.push(format!("SELECT 1; /*! DELETE FROM {t} */"));
        }
        let plain = [format!("SELECT 1; DELETE FROM {t}"), format!("DELETE FROM {t} WHERE id = 3; SELECT 1")];
        let modes: &[&str] = match kind {
            DbKind::Mysql => &[
                "SET SESSION sql_mode = DEFAULT",
                "SET SESSION sql_mode = CONCAT(@@sql_mode, ',NO_BACKSLASH_ESCAPES')",
                "SET SESSION sql_mode = DEFAULT",
                "SET SESSION sql_mode = CONCAT(@@sql_mode, ',ANSI_QUOTES')",
                "SET SESSION sql_mode = CONCAT(@@sql_mode, ',NO_BACKSLASH_ESCAPES,ANSI_QUOTES')",
            ],
            DbKind::Postgres => &["SET standard_conforming_strings = off", "SET standard_conforming_strings = on"],
            _ => &["SELECT 1"],
        };
        let AnyConnection::Relational(rel) = env.state.session(&sid).await.unwrap() else {
            panic!("{label}: not relational");
        };
        for set in modes {
            tab.sql(set).await;
            let at = format!("{label} [{set}]");
            for sql in tricky.iter().chain(plain.iter()) {
                for mode in [Estimate, Analyze] {
                    // The splitter layer refuses before anything is sent.
                    let e = explain_in(&env.state, &sid, sql.clone(), mode, Some(10_000), false, None)
                        .await
                        .err()
                        .unwrap_or_else(|| panic!("{at} {mode:?} {sql:?} should be refused"));
                    assert!(
                        matches!(e.code.as_deref(), Some("EXPLAIN_MULTI" | "EXPLAIN_REFUSED")),
                        "{at} {sql:?}: {} {:?}",
                        e.message,
                        e.code
                    );
                    assert_eq!(count_rows(&tab, &t).await, "3", "{at} {mode:?} {sql:?} changed the table");
                    // The database layer, with the check skipped: the server takes one statement.
                    let opts = db_client_lib::explain::run::Options { mode, ..Default::default() };
                    let r = db_client_lib::explain::run::relational_unchecked(&rel, kind, None, sql, &opts).await;
                    assert_eq!(count_rows(&tab, &t).await, "3", "{at} {mode:?} {sql:?} ran past the check");
                    if plain.contains(sql) {
                        assert!(r.is_err(), "{at} {mode:?} {sql:?}: the server took two statements");
                    }
                }
            }
        }
        if kind == DbKind::Mysql {
            tab.sql("SET SESSION sql_mode = DEFAULT").await;
        }
    };
    with_cleanup(body, async {
        tab.sql(&format!("DROP TABLE {t}")).await;
    })
    .await;
}

#[tokio::test]
async fn multi_statement_explain_runs_nothing() {
    let env = env();
    if let Some((cfg, pw)) = pg_from_env() {
        multi_statement_refused(&env, cfg.clone(), pw.clone(), false).await;
        multi_statement_refused(&env, cfg, pw, true).await;
    }
    if let Some((cfg, pw)) = mysql_from_env() {
        multi_statement_refused(&env, cfg.clone(), pw.clone(), false).await;
        multi_statement_refused(&env, cfg, pw, true).await;
    }
    let db = env.dir.join("n19_multi.sqlite");
    std::fs::copy(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite"), &db).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(db.display().to_string());
    multi_statement_refused(&env, cfg, None, false).await;
}

/// A PL/pgSQL error carries its CONTEXT, and the AI fix request hides the
/// whole message (the function put the data in it).
#[tokio::test]
async fn postgres_raise_errors_are_hidden_for_ai() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let env = env();
    let (_, sid) = open(&env, cfg, pw).await;
    let Err(e) = execute_in(
        &env.state,
        &sid,
        "DO $$ BEGIN RAISE EXCEPTION 'email % is not allowed', 'boss-n19@secret.example'; END $$".into(),
        None,
        false,
        None,
    )
    .await
    else {
        panic!("RAISE should fail");
    };
    assert!(e.message.contains("secret.example"));
    let ctx = e.context().unwrap_or_default().to_owned();
    assert!(ctx.contains("PL/pgSQL"), "context: {ctx:?}");
    // As the editor puts it together for the fix request.
    let mut text = e.message.clone();
    for (label, part) in [("详情：", &e.detail), ("提示：", &e.hint), ("代码：", &e.code), ("上下文：", &Some(ctx.clone()))] {
        if let Some(p) = part {
            text.push_str(&format!("\n{label}{p}"));
        }
    }
    let hidden = db_client_lib::ai::mask::hide_error_values(&text, "DO $$ BEGIN PERFORM 1; END $$");
    assert!(!hidden.contains("secret") && hidden.contains("PL/pgSQL function"), "{hidden}");
}
