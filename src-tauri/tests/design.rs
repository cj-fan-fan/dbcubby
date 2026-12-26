//! Table designer against real databases, through the code the UI calls
//! (`commands::design::*_in`):
//!
//! - every sample table opened and saved unchanged gives no statement;
//! - a table with every feature is created from a design, read back and compared, then
//!   changed item by item (rename, add, type, default, NULL, index, foreign key, check,
//!   comment, drop), each change read back;
//! - the foreign-key precheck finds the rows that would break it;
//! - PostgreSQL: a failure halfway rolls everything back; a type change without automatic
//!   cast asks for USING;
//! - MySQL: a failure halfway reports what ran and what did not;
//! - SQLite: a rebuild keeps rows, indexes, triggers, foreign keys, views and the
//!   AUTOINCREMENT counter (on a copy of `examples/sample.sqlite`), and writes every column
//!   it did not change back as `sqlite_master` had it, defaults included;
//! - columns a change does not touch keep their defaults: PostgreSQL leaves them alone,
//!   MySQL writes a moved column again whole and it comes back the same;
//! - sidebar operations: copy (structure and data), rename, empty, drop.
//!
//! SQLite always runs. PostgreSQL runs with `TEST_PG_URL`, MySQL with `TEST_MYSQL_URL`.
//! Tables and types are named `design_test_<random>…` and dropped at the end, also when an
//! assertion fails.

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::FutureExt;

use db_client_lib::commands::design::{
    apply_in, load_in, op_run_in, plan_in, precheck_in, PlanRequest,
};
use db_client_lib::commands::query::execute_in;
use db_client_lib::design::apply::StepStatus;
use db_client_lib::design::ddl::{ExecMode, Role};
use db_client_lib::design::model::*;
use db_client_lib::design::ops::TableOp;
use db_client_lib::drivers::{DbKind, TableRef};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::{History, HistoryQuery};
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::value::Cell;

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
    let dir = std::env::temp_dir().join(format!("dbclient-design-{}", uuid::Uuid::new_v4()));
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
        name: format!("{kind:?} design test"),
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

fn col(id: &str, name: &str, t: &str) -> Column {
    Column {
        id: id.into(),
        name: name.into(),
        data_type: t.into(),
        nullable: true,
        ..Default::default()
    }
}

fn by_name<'a>(t: &'a TableDesign, name: &str) -> &'a Column {
    t.columns
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| {
            panic!(
                "no column {name} in {:?}",
                t.columns.iter().map(|c| &c.name).collect::<Vec<_>>()
            )
        })
}

fn by_name_mut<'a>(t: &'a mut TableDesign, name: &str) -> &'a mut Column {
    t.columns
        .iter_mut()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no column {name}"))
}

/// One designer tab.
struct Tab<'a> {
    env: &'a Env,
    kind: DbKind,
    sid: String,
    /// Database / schema.
    at: TableRef,
}

impl Tab<'_> {
    fn table(&self, name: &str) -> TableRef {
        TableRef {
            name: name.into(),
            ..self.at.clone()
        }
    }

    async fn load(&self, name: &str) -> (TableDesign, Option<u64>) {
        let l = load_in(&self.env.state, &self.sid, &self.table(name))
            .await
            .unwrap_or_else(|e| panic!("load {name}: {e} {:?}", e.hint));
        (l.loaded.design, l.loaded.stats.rows)
    }

    fn request(&self, original: Option<&TableDesign>, edited: &TableDesign) -> PlanRequest {
        // Through JSON, the way the UI sends it.
        let edited: TableDesign =
            serde_json::from_value(serde_json::to_value(edited).unwrap()).unwrap();
        PlanRequest {
            table: self.table(original.map(|o| o.name.as_str()).unwrap_or("")),
            original: original.cloned(),
            edited,
            using: Default::default(),
            rows: None,
        }
    }

    async fn plan(
        &self,
        original: Option<&TableDesign>,
        edited: &TableDesign,
    ) -> db_client_lib::design::ddl::DesignPlan {
        plan_in(&self.env.state, &self.sid, &self.request(original, edited))
            .await
            .unwrap()
    }

    /// Saves and expects success; returns the table read back.
    async fn save(&self, original: Option<&TableDesign>, edited: &TableDesign) -> TableDesign {
        let req = self.request(original, edited);
        let saved = apply_in(&self.env.state, &self.sid, &req)
            .await
            .unwrap_or_else(|e| panic!("save: {e} {:?}", e.hint));
        if let Some(e) = &saved.outcome.error {
            let sqls: Vec<&str> = saved
                .plan
                .statements
                .iter()
                .map(|s| s.sql.as_str())
                .collect();
            panic!(
                "save failed: {} {:?} {:?}\n{}",
                e.message,
                e.detail,
                e.hint,
                sqls.join("\n")
            );
        }
        let (back, _) = self.load(&edited.name).await;
        let again = self.plan(Some(&back), &back).await;
        assert!(
            again.statements.is_empty(),
            "read back, unchanged: {:?}",
            again.statements
        );
        back
    }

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

    /// Every table of the database / schema opens and saves unchanged with no statement.
    async fn samples_unchanged(&self, names: &[&str]) {
        for name in names {
            let (t, _) = self.load(name).await;
            assert!(!t.columns.is_empty(), "{name}: no columns");
            let p = self.plan(Some(&t), &t).await;
            assert!(
                p.statements.is_empty() && p.errors.is_empty(),
                "{name}: {:?} {:?}",
                p.statements,
                p.errors
            );
        }
    }
}

async fn history(env: &Env) -> Vec<String> {
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    env.state
        .history
        .list(&HistoryQuery {
            limit: Some(1000),
            ..Default::default()
        })
        .unwrap()
        .into_iter()
        .map(|e| e.statement)
        .collect()
}

// ---------------------------------------------------------------------------------------
// The scenario of every database
// ---------------------------------------------------------------------------------------

/// A new table with: an auto key, a default value ('' and a word), an expression default,
/// NOT NULL, a generated column, a comment, an index, a unique key, a check, a foreign key.
fn full_table(kind: DbKind, name: &str, parent: &str) -> TableDesign {
    let (int, text, varchar, dec, ts) = match kind {
        DbKind::Mysql => ("int", "text", "varchar", "decimal", "datetime"),
        DbKind::Postgres => ("integer", "text", "varchar", "numeric", "timestamptz"),
        _ => ("INTEGER", "TEXT", "VARCHAR", "DECIMAL", "TEXT"),
    };
    let mut id = col("new:id", "id", int);
    id.nullable = false;
    id.auto = Some(match kind {
        DbKind::Postgres => AutoKind::IdentityByDefault,
        _ => AutoKind::Increment,
    });
    let mut code = col("new:code", "code", varchar);
    code.length = Some("20".into());
    code.nullable = false;
    code.default = Some(DefaultValue::Value(String::new()));
    let mut status = col("new:status", "status", varchar);
    status.length = Some("10".into());
    status.default = Some(DefaultValue::Value("new".into()));
    let mut price = col("new:price", "price", dec);
    price.length = Some("10".into());
    price.scale = Some("2".into());
    price.default = Some(DefaultValue::Value("0".into()));
    let mut created = col("new:created", "created_at", ts);
    created.default = Some(DefaultValue::Expression("CURRENT_TIMESTAMP".into()));
    let mut double = col("new:double", "double_price", dec);
    double.length = Some("12".into());
    double.scale = Some("2".into());
    double.generated = Some(Generated {
        expression: "price * 2".into(),
        stored: true,
    });
    let parent_id = col("new:parent", "parent_id", int);
    let mut note = col("new:note", "note", text);
    if kind != DbKind::Sqlite {
        note.comment = Some("备注 it's".into());
    }
    let mut t = TableDesign {
        name: name.into(),
        columns: vec![id, code, status, price, created, double, parent_id, note],
        primary_key: Some(PrimaryKey {
            name: None,
            columns: vec!["new:id".into()],
            inline: false,
        }),
        indexes: vec![Index {
            id: "new:ix".into(),
            name: format!("{name}_status_idx"),
            parts: vec![
                IndexPart {
                    column: Some("new:status".into()),
                    ..Default::default()
                },
                IndexPart {
                    column: Some("new:created".into()),
                    descending: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
        checks: vec![Check {
            id: "new:ck".into(),
            name: format!("{name}_price_ck"),
            expression: "price >= 0".into(),
        }],
        foreign_keys: vec![ForeignKey {
            id: "new:fk".into(),
            name: format!("{name}_parent_fk"),
            columns: vec!["new:parent".into()],
            ref_table: parent.into(),
            ref_columns: vec!["id".into()],
            on_delete: FkAction::SetNull,
            ..Default::default()
        }],
        ..Default::default()
    };
    if kind != DbKind::Sqlite {
        t.comment = Some("设计器测试".into());
    }
    match kind {
        DbKind::Mysql => t.indexes.push(Index {
            id: "new:uq".into(),
            name: format!("{name}_code_uq"),
            parts: vec![IndexPart {
                column: Some("new:code".into()),
                ..Default::default()
            }],
            unique: true,
            ..Default::default()
        }),
        _ => t.uniques.push(Unique {
            id: "new:uq".into(),
            name: if kind == DbKind::Postgres {
                format!("{name}_code_uq")
            } else {
                String::new()
            },
            columns: vec!["new:code".into()],
        }),
    }
    t
}

fn parent_table(kind: DbKind, name: &str) -> TableDesign {
    let (int, text) = match kind {
        DbKind::Mysql => ("int", "text"),
        DbKind::Postgres => ("integer", "text"),
        _ => ("INTEGER", "TEXT"),
    };
    let mut id = col("new:id", "id", int);
    id.nullable = false;
    TableDesign {
        name: name.into(),
        columns: vec![id, col("new:name", "name", text)],
        primary_key: Some(PrimaryKey {
            name: None,
            columns: vec!["new:id".into()],
            inline: false,
        }),
        ..Default::default()
    }
}

async fn scenario(tab: &Tab<'_>, s: &str) {
    let kind = tab.kind;
    let parent = format!("design_test_{s}_parent");
    let main = format!("design_test_{s}_main");

    // Create.
    let p = tab.save(None, &parent_table(kind, &parent)).await;
    assert_eq!(p.columns.len(), 2);
    let want = full_table(kind, &main, &parent);
    let plan = tab.plan(None, &want).await;
    assert!(plan.create && plan.errors.is_empty(), "{:?}", plan.errors);
    let t = tab.save(None, &want).await;

    // Read back: what was asked for.
    let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "id",
            "code",
            "status",
            "price",
            "created_at",
            "double_price",
            "parent_id",
            "note"
        ]
    );
    assert_eq!(t.pk_columns(), [by_name(&t, "id").id.clone()]);
    let id = by_name(&t, "id");
    assert!(!id.nullable);
    assert_eq!(
        id.auto,
        Some(if kind == DbKind::Postgres {
            AutoKind::IdentityByDefault
        } else {
            AutoKind::Increment
        }),
        "{id:?}"
    );
    let code = by_name(&t, "code");
    assert!(!code.nullable);
    assert_eq!(
        code.default,
        Some(DefaultValue::Value(String::new())),
        "'' is not 'no default'"
    );
    assert_eq!(code.length.as_deref(), Some("20"));
    assert_eq!(
        by_name(&t, "status").default,
        Some(DefaultValue::Value("new".into()))
    );
    assert_eq!(
        by_name(&t, "price").default,
        Some(DefaultValue::Value(if kind == DbKind::Mysql {
            "0.00".into()
        } else {
            "0".into()
        }))
    );
    assert!(
        matches!(&by_name(&t, "created_at").default, Some(DefaultValue::Expression(e)) if e.to_uppercase().contains("CURRENT_TIMESTAMP")),
        "{:?}",
        by_name(&t, "created_at").default
    );
    let g = by_name(&t, "double_price")
        .generated
        .clone()
        .expect("generated");
    assert!(g.stored && g.expression.contains("price"), "{g:?}");
    assert_eq!(
        by_name(&t, "status").default,
        Some(DefaultValue::Value("new".into()))
    );
    if kind != DbKind::Sqlite {
        assert_eq!(by_name(&t, "note").comment.as_deref(), Some("备注 it's"));
        assert_eq!(t.comment.as_deref(), Some("设计器测试"));
    }
    let ix = t
        .indexes
        .iter()
        .find(|i| i.name == format!("{main}_status_idx"))
        .expect("index");
    assert_eq!(ix.parts.len(), 2);
    assert!(!ix.parts[0].descending && ix.parts[1].descending);
    match kind {
        DbKind::Mysql => assert!(t
            .indexes
            .iter()
            .any(|i| i.unique && i.name == format!("{main}_code_uq"))),
        _ => assert_eq!(t.uniques.len(), 1),
    }
    assert_eq!(t.checks.len(), 1, "{:?}", t.checks);
    assert!(t.checks[0].expression.contains("price"));
    assert_eq!(t.foreign_keys.len(), 1);
    let fk = &t.foreign_keys[0];
    assert_eq!(
        (
            fk.ref_table.as_str(),
            fk.ref_columns.as_slice(),
            fk.on_delete
        ),
        (parent.as_str(), &["id".to_owned()][..], FkAction::SetNull)
    );
    if kind != DbKind::Sqlite {
        assert_eq!(fk.name, format!("{main}_parent_fk"));
    }

    // Data, so changes have something to keep.
    let q = |s: &str| {
        db_client_lib::drivers::quote_ident(s, if kind == DbKind::Mysql { '`' } else { '"' })
    };
    let tq = |name: &str| match kind {
        DbKind::Postgres => format!("public.{}", q(name)),
        _ => q(name),
    };
    tab.sql(&format!(
        "INSERT INTO {} (id, name) VALUES (1, 'p')",
        tq(&parent)
    ))
    .await;
    tab.sql(&format!("INSERT INTO {} (code, status, price, parent_id, note) VALUES ('a', 'x', 1.5, 1, 'n1'), ('b', NULL, 2, NULL, NULL)", tq(&main))).await;

    // 1. Rename a column: a RENAME, the data stays.
    let mut e = t.clone();
    by_name_mut(&mut e, "note").name = "remark".into();
    let plan = tab.plan(Some(&t), &e).await;
    assert!(
        plan.statements
            .iter()
            .any(|s| s.sql.contains("RENAME COLUMN")),
        "{:?}",
        plan.statements
    );
    assert!(
        !plan.statements.iter().any(|s| s.sql.contains("DROP")),
        "{:?}",
        plan.statements
    );
    let t = tab.save(Some(&t), &e).await;
    assert_eq!(
        tab.value(&format!(
            "SELECT remark FROM {} WHERE code = 'a'",
            tq(&main)
        ))
        .await,
        "n1"
    );

    // 2. Add a column with a default.
    let mut e = t.clone();
    let mut qty = col(
        "new:qty",
        "qty",
        if kind == DbKind::Postgres {
            "integer"
        } else if kind == DbKind::Mysql {
            "int"
        } else {
            "INTEGER"
        },
    );
    qty.nullable = false;
    qty.default = Some(DefaultValue::Value("1".into()));
    e.columns.push(qty);
    let t = tab.save(Some(&t), &e).await;
    assert_eq!(
        tab.value(&format!("SELECT qty FROM {} WHERE code = 'b'", tq(&main)))
            .await,
        "1"
    );

    // 3. Type change: varchar(10) → varchar(40); the value stays.
    let mut e = t.clone();
    by_name_mut(&mut e, "status").length = Some("40".into());
    let plan = tab.plan(Some(&t), &e).await;
    assert!(!plan.dangerous, "longer is safe: {:?}", plan.statements);
    let t = tab.save(Some(&t), &e).await;
    assert_eq!(by_name(&t, "status").length.as_deref(), Some("40"));
    assert_eq!(
        tab.value(&format!(
            "SELECT status FROM {} WHERE code = 'a'",
            tq(&main)
        ))
        .await,
        "x"
    );

    // 4. Default: value → none; '' stays ''.
    let mut e = t.clone();
    by_name_mut(&mut e, "status").default = None;
    let t = tab.save(Some(&t), &e).await;
    assert_eq!(by_name(&t, "status").default, None);
    assert_eq!(
        by_name(&t, "code").default,
        Some(DefaultValue::Value(String::new()))
    );

    // 5. NOT NULL with a NULL in the data: the precheck finds it.
    let mut e = t.clone();
    by_name_mut(&mut e, "status").nullable = false;
    let checks = precheck_in(&tab.env.state, &tab.sid, &tab.request(Some(&t), &e))
        .await
        .unwrap();
    let nulls = checks
        .iter()
        .find(|c| c.subject.contains("status"))
        .unwrap_or_else(|| panic!("{checks:?}"));
    assert_eq!(nulls.count, 1);
    assert!(nulls.blocking);
    tab.sql(&format!(
        "UPDATE {} SET status = 'y' WHERE status IS NULL",
        tq(&main)
    ))
    .await;
    let t = tab.save(Some(&t), &e).await;
    assert!(!by_name(&t, "status").nullable);

    // 6. A new index, a new check, a comment.
    let mut e = t.clone();
    e.indexes.push(Index {
        id: "new:ix2".into(),
        name: format!("{main}_qty_idx"),
        parts: vec![IndexPart {
            column: Some(by_name(&t, "qty").id.clone()),
            ..Default::default()
        }],
        unique: false,
        ..Default::default()
    });
    e.checks.push(Check {
        id: "new:ck2".into(),
        name: format!("{main}_qty_ck"),
        expression: "qty > 0".into(),
    });
    if kind != DbKind::Sqlite {
        by_name_mut(&mut e, "qty").comment = Some("数量".into());
    }
    let t = tab.save(Some(&t), &e).await;
    assert!(t
        .indexes
        .iter()
        .any(|i| i.name == format!("{main}_qty_idx")));
    assert_eq!(t.checks.len(), 2);

    // 7. A foreign key the data breaks: the precheck counts and shows the rows.
    tab.sql(&format!(
        "INSERT INTO {} (code, status, price, qty) VALUES ('c', 's', 3, 99)",
        tq(&main)
    ))
    .await;
    let mut e = t.clone();
    e.foreign_keys.push(ForeignKey {
        id: "new:fk2".into(),
        name: format!("{main}_qty_fk"),
        columns: vec![by_name(&t, "qty").id.clone()],
        ref_table: parent.clone(),
        ref_columns: vec!["id".into()],
        ..Default::default()
    });
    let checks = precheck_in(&tab.env.state, &tab.sid, &tab.request(Some(&t), &e))
        .await
        .unwrap();
    let fkc = checks
        .iter()
        .find(|c| c.subject.contains("_qty_fk"))
        .unwrap_or_else(|| panic!("{checks:?}"));
    assert_eq!(fkc.count, 1, "qty 99 has no parent: {fkc:?}");
    assert!(!fkc.samples.is_empty() && fkc.samples.len() <= 5);

    // 8. Drop a column: dangerous.
    let mut e = t.clone();
    e.columns.retain(|c| c.name != "remark");
    let plan = tab.plan(Some(&t), &e).await;
    assert!(plan.dangerous);
    let t = tab.save(Some(&t), &e).await;
    assert!(t.columns.iter().all(|c| c.name != "remark"));
    assert_eq!(
        tab.value(&format!("SELECT count(*) FROM {}", tq(&main)))
            .await,
        "3"
    );
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

fn sample_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite")
}

/// A copy of `examples/sample.sqlite` in the test's directory, open in a session; also the
/// connection id.
async fn sqlite_copy(env: &Env) -> (Tab<'_>, String) {
    let db = env.dir.join("sample.sqlite");
    std::fs::copy(sample_path(), &db).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(db.display().to_string());
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    let sid = env.state.open_session(&id, None).await.unwrap();
    (
        Tab {
            env,
            kind: DbKind::Sqlite,
            sid,
            at: TableRef {
                database: "main".into(),
                schema: None,
                name: String::new(),
            },
        },
        id,
    )
}

#[tokio::test]
async fn sqlite_design() {
    let env = env();
    let sample = sample_path();
    let original = std::fs::read(&sample).unwrap();
    let (tab, id) = sqlite_copy(&env).await;

    tab.samples_unchanged(&[
        "customers",
        "products",
        "orders",
        "order_items",
        "app_settings",
    ])
    .await;
    scenario(&tab, &suffix()).await;

    // Rebuild of a sample table: a trigger, rows, indexes, foreign keys, views and the
    // AUTOINCREMENT counter survive.
    tab.sql("PRAGMA foreign_keys = ON").await;
    tab.sql("CREATE TABLE audit (id INTEGER PRIMARY KEY AUTOINCREMENT, msg TEXT)")
        .await;
    tab.sql("CREATE TRIGGER orders_audit AFTER UPDATE ON orders BEGIN INSERT INTO audit (msg) VALUES ('order ' || NEW.id); END").await;
    tab.sql("INSERT INTO audit (msg) VALUES ('x')").await;
    tab.sql("DELETE FROM audit").await;
    let rows_before = tab.value("SELECT count(*) FROM orders").await;
    let items_before = tab.value("SELECT count(*) FROM order_items").await;
    let (orders, _) = tab.load("orders").await;
    let mut e = orders.clone();
    // Reorder and retype: only a rebuild can.
    let last = e.columns.pop().unwrap();
    e.columns.insert(1, last);
    let mut extra = col("new:x", "channel", "TEXT");
    extra.default = Some(DefaultValue::Value("web".into()));
    extra.nullable = false;
    e.columns.push(extra);
    let plan = tab.plan(Some(&orders), &e).await;
    assert_eq!(plan.mode, ExecMode::Rebuild, "{:?}", plan.statements);
    assert!(plan.statements.iter().any(|s| s.role == Role::FkOff));
    assert!(plan.notes.iter().any(|n| n.contains("重建整张表")));
    let back = tab.save(Some(&orders), &e).await;
    assert_eq!(back.columns[1].name, orders.columns.last().unwrap().name);
    assert_eq!(tab.value("SELECT count(*) FROM orders").await, rows_before);
    assert_eq!(
        tab.value("SELECT count(*) FROM order_items").await,
        items_before
    );
    assert_eq!(tab.value("SELECT channel FROM orders LIMIT 1").await, "web");
    assert_eq!(tab.value("SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_orders_customer'").await, "1");
    assert_eq!(
        tab.value(
            "SELECT count(*) FROM sqlite_master WHERE type = 'trigger' AND name = 'orders_audit'"
        )
        .await,
        "1"
    );
    assert_eq!(
        tab.value("SELECT count(*) FROM pragma_foreign_key_check")
            .await,
        "0"
    );
    assert_eq!(
        tab.value("PRAGMA foreign_keys").await,
        "1",
        "foreign keys back on"
    );
    tab.sql("SELECT * FROM v_order_summary LIMIT 1").await;
    tab.sql("UPDATE orders SET status = status WHERE id = (SELECT min(id) FROM orders)")
        .await;
    assert_eq!(
        tab.value("SELECT count(*) FROM audit").await,
        "1",
        "the trigger fires"
    );
    let (items, _) = tab.load("order_items").await;
    assert!(items.foreign_keys.iter().any(|f| f.ref_table == "orders"));
    assert_eq!(back.foreign_keys.len(), orders.foreign_keys.len());
    assert_eq!(back.checks.len(), orders.checks.len());

    // A rebuild that breaks a view rolls back.
    let mut e = back.clone();
    let used = e
        .columns
        .iter()
        .position(|c| c.name == "status")
        .expect("status");
    e.columns.remove(used);
    let req = tab.request(Some(&back), &e);
    let saved = apply_in(&env.state, &tab.sid, &req).await.unwrap();
    if saved.outcome.ok {
        // The views do not use it: fine, it was dropped.
        let (now, _) = tab.load("orders").await;
        assert!(now.columns.iter().all(|c| c.name != "status"));
    } else {
        assert!(saved.outcome.rolled_back);
        let (now, _) = tab.load("orders").await;
        assert_eq!(now, back, "rolled back");
        assert_eq!(tab.value("PRAGMA foreign_keys").await, "1");
    }

    // Sidebar operations.
    let t = TableRef {
        database: "main".into(),
        schema: None,
        name: "products".into(),
    };
    op_run_in(
        &env.state,
        &id,
        &t,
        &TableOp::Copy {
            new_name: "products_copy".into(),
            with_data: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        tab.value("SELECT count(*) FROM products_copy").await,
        tab.value("SELECT count(*) FROM products").await
    );
    let (copy, _) = tab.load("products_copy").await;
    let (src, _) = tab.load("products").await;
    assert_eq!(copy.columns.len(), src.columns.len());
    let tc = TableRef {
        name: "products_copy".into(),
        ..t.clone()
    };
    op_run_in(&env.state, &id, &tc, &TableOp::Truncate)
        .await
        .unwrap();
    assert_eq!(tab.value("SELECT count(*) FROM products_copy").await, "0");
    op_run_in(
        &env.state,
        &id,
        &tc,
        &TableOp::Rename {
            new_name: "products_old".into(),
        },
    )
    .await
    .unwrap();
    let to = TableRef {
        name: "products_old".into(),
        ..t.clone()
    };
    op_run_in(&env.state, &id, &to, &TableOp::Drop)
        .await
        .unwrap();
    assert_eq!(
        tab.value("SELECT count(*) FROM sqlite_master WHERE name LIKE 'products_%'")
            .await,
        "0"
    );

    let h = history(&env).await;
    assert!(
        h.iter()
            .any(|s| s.starts_with("CREATE TABLE \"_dbclient_new_orders\"")),
        "DDL in the history"
    );
    assert!(h
        .iter()
        .any(|s| s.starts_with("DROP TABLE \"products_old\"")));

    let _ = env.state.close_session(&tab.sid).await;
    assert!(
        std::fs::read(&sample).unwrap() == original,
        "examples/sample.sqlite was changed"
    );
}

/// A definition without its layout: runs of whitespace become one space, and none is kept
/// next to `(`, `)` or `,`. Quoted text stays as it is, so `0` and `'0'` still differ.
fn layout_free(s: &str) -> String {
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut space = false;
    for ch in s.trim().chars() {
        if let Some(q) = quote {
            out.push(ch);
            if ch == q {
                quote = None;
            }
            continue;
        }
        if ch.is_whitespace() {
            space = true;
            continue;
        }
        if space && !matches!(ch, '(' | ')' | ',') && !out.ends_with(['(', ',']) {
            out.push(' ');
        }
        space = false;
        quote = match ch {
            '\'' | '"' | '`' => Some(ch),
            '[' => Some(']'),
            _ => None,
        };
        out.push(ch);
    }
    out
}

/// The column definitions of a SQLite CREATE TABLE as (name, the rest without its layout);
/// table constraints are left out.
fn sqlite_column_defs(create: &str) -> Vec<(String, String)> {
    let body = &create[create.find('(').unwrap() + 1..create.rfind(')').unwrap()];
    let mut parts = Vec::new();
    let (mut depth, mut quote, mut start) = (0, None::<char>, 0);
    for (i, ch) in body.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' | '`' => quote = Some(ch),
            '[' => quote = Some(']'),
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&body[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&body[start..]);
    let keyword = |p: &str, k: &str| {
        p.len() >= k.len()
            && p[..k.len()].eq_ignore_ascii_case(k)
            && !p[k.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
    };
    parts
        .into_iter()
        .map(str::trim)
        .filter(|p| {
            !["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"]
                .iter()
                .any(|k| keyword(p, k))
        })
        .map(|p| {
            let end = match p.chars().next() {
                Some(q @ ('"' | '`' | '[')) => p[1..]
                    .find(if q == '[' { ']' } else { q })
                    .map_or(p.len(), |i| i + 2),
                _ => p.find(char::is_whitespace).unwrap_or(p.len()),
            };
            (
                p[..end].trim_matches(['"', '`', '[', ']']).to_owned(),
                layout_free(&p[end..]),
            )
        })
        .collect()
}

/// What a SQLite table looks like: the column definitions in `sqlite_master`, the columns as
/// `table_xinfo` reports them (type without spaces) and every stored value, by column.
#[derive(Debug)]
struct SqliteShape {
    defs: Vec<(String, String)>,
    info: Vec<(String, String)>,
    data: Vec<(String, String)>,
}

impl SqliteShape {
    async fn read(tab: &Tab<'_>, table: &str) -> Self {
        let n = db_client_lib::drivers::quote_ident(table, '\'');
        let sql = tab
            .value(&format!(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = {n}"
            ))
            .await;
        let info: Vec<(String, String)> = tab
            .sql(&format!(
                "SELECT name, replace(type, ' ', '') || '|' || \"notnull\" || '|' || quote(dflt_value) || '|' || pk || '|' || hidden \
                 FROM pragma_table_xinfo({n}) ORDER BY cid"
            ))
            .await
            .into_iter()
            .map(|r| match (&r[0], &r[1]) {
                (Cell::Text(a), Cell::Text(b)) => (a.clone(), b.clone()),
                other => panic!("{other:?}"),
            })
            .collect();
        let mut data = Vec::new();
        for (name, _) in &info {
            let c = db_client_lib::drivers::quote_ident(name, '"');
            let t = db_client_lib::drivers::quote_ident(table, '"');
            data.push((name.clone(), tab.value(&format!("SELECT group_concat(v, ',') FROM (SELECT quote({c}) AS v FROM {t} ORDER BY rowid)")).await));
        }
        SqliteShape {
            defs: sqlite_column_defs(&sql),
            info,
            data,
        }
    }

    /// Everything about the columns other than `changed` is the same in both.
    fn assert_same_except(&self, after: &SqliteShape, changed: &str) {
        let others = |v: &[(String, String)]| {
            v.iter()
                .filter(|(n, _)| n != changed)
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            others(&self.defs),
            others(&after.defs),
            "column definitions in sqlite_master"
        );
        assert_eq!(others(&self.info), others(&after.info), "table_xinfo");
        assert_eq!(others(&self.data), others(&after.data), "stored values");
    }
}

#[test]
fn layout_free_keeps_quoted_text() {
    assert_eq!(
        layout_free("DECIMAL(12, 2)  NOT NULL DEFAULT 0"),
        "DECIMAL(12,2) NOT NULL DEFAULT 0"
    );
    assert_eq!(
        layout_free("TEXT DEFAULT ( datetime('now', ' utc') )"),
        "TEXT DEFAULT(datetime('now',' utc'))"
    );
    assert_ne!(layout_free("DEFAULT 0"), layout_free("DEFAULT '0'"));
    let defs = sqlite_column_defs("CREATE TABLE t (\n  \"a b\" INTEGER PRIMARY KEY,\n  c TEXT DEFAULT 'x, y',\n  PRIMARY KEY(a),\n  UNIQUE(c)\n) STRICT");
    assert_eq!(
        defs,
        [
            ("a b".to_owned(), "INTEGER PRIMARY KEY".to_owned()),
            ("c".to_owned(), "TEXT DEFAULT 'x, y'".to_owned())
        ]
    );
}

/// A rebuild writes every column again: the ones that did not change come back as they were,
/// defaults included (numbers, strings, expressions), and keep their values. Runs on a copy
/// of `examples/sample.sqlite`.
#[tokio::test]
async fn sqlite_rebuild_keeps_other_columns() {
    let env = env();
    let original = std::fs::read(sample_path()).unwrap();
    let (tab, _) = sqlite_copy(&env).await;
    // Every way to write a default, in the column order the designer writes back
    // (type, NOT NULL, DEFAULT, COLLATE).
    tab.sql(
        "CREATE TABLE defaults_probe (
           id        INTEGER PRIMARY KEY,
           n_int     INTEGER NOT NULL DEFAULT 0,
           n_neg     INTEGER DEFAULT -1,
           n_plus    INTEGER DEFAULT +5,
           n_real    REAL DEFAULT 1.5,
           n_exp     REAL DEFAULT 1e3,
           n_hex     INTEGER DEFAULT 0x10,
           n_text    TEXT DEFAULT 0,
           n_any     DEFAULT 0,
           s_any     DEFAULT '0',
           s_int     INTEGER DEFAULT '7',
           s_quote   TEXT DEFAULT 'it''s',
           s_empty   TEXT NOT NULL DEFAULT '',
           s_nocase  TEXT DEFAULT 'Abc' COLLATE NOCASE,
           b_true    BOOLEAN DEFAULT TRUE,
           b_one     BOOLEAN NOT NULL DEFAULT 1,
           t_now     DATETIME DEFAULT CURRENT_TIMESTAMP,
           t_expr    TEXT DEFAULT (datetime('now')),
           t_date    DATE DEFAULT CURRENT_DATE,
           x_blob    BLOB DEFAULT X'00FF',
           e_sum     INTEGER DEFAULT (1 + 2),
           e_null    TEXT DEFAULT NULL,
           e_name    TEXT DEFAULT abc,
           note      TEXT
         )",
    )
    .await;
    let fixed = "n_int, n_neg, n_plus, n_real, n_exp, n_hex, n_text, n_any, s_any, s_int, s_quote, s_empty, s_nocase, b_true, b_one, x_blob, e_sum, e_null, e_name";
    let row_of = |id: u32| {
        let cols: Vec<String> = fixed
            .split(", ")
            .map(|c| format!("typeof({c}) || ':' || quote({c})"))
            .collect();
        format!("SELECT {} || '|' || typeof(t_now) || typeof(t_expr) || typeof(t_date) FROM defaults_probe WHERE id = {id}", cols.join(" || ',' || "))
    };
    tab.sql("INSERT INTO defaults_probe (id) VALUES (1)").await;
    let defaults_before = tab.value(&row_of(1)).await;

    for (table, changed) in [("customers", "city"), ("defaults_probe", "note")] {
        let before = SqliteShape::read(&tab, table).await;
        let (t, _) = tab.load(table).await;
        let mut e = t.clone();
        let c = by_name_mut(&mut e, changed);
        c.data_type = "VARCHAR".into();
        c.length = Some("100".into());
        let plan = tab.plan(Some(&t), &e).await;
        assert_eq!(
            plan.mode,
            ExecMode::Rebuild,
            "{table}: {:?}",
            plan.statements
        );
        tab.save(Some(&t), &e).await;
        let after = SqliteShape::read(&tab, table).await;
        before.assert_same_except(&after, changed);
        let def = after
            .defs
            .iter()
            .find(|(n, _)| n == changed)
            .map(|(_, d)| d.as_str());
        assert!(
            def.is_some_and(|d| d.starts_with("VARCHAR(100)")),
            "{table}.{changed}: {def:?}"
        );
    }

    // New rows get the same defaults as before.
    tab.sql("INSERT INTO defaults_probe (id) VALUES (2)").await;
    assert_eq!(tab.value(&row_of(2)).await, defaults_before);

    let _ = env.state.close_session(&tab.sid).await;
    assert!(
        std::fs::read(sample_path()).unwrap() == original,
        "examples/sample.sqlite was changed"
    );
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn postgres_design() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let database = cfg.database.clone().unwrap_or_default();
    let env = env();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    let sid = env.state.open_session(&id, None).await.unwrap();
    let s = suffix();
    let tab = Tab {
        env: &env,
        kind: DbKind::Postgres,
        sid: sid.clone(),
        at: TableRef {
            database: database.clone(),
            schema: Some("public".into()),
            name: String::new(),
        },
    };
    let enum_type = format!("design_test_{s}_mood");
    let body = async {
        tab.samples_unchanged(&[
            "customers",
            "products",
            "orders",
            "order_items",
            "type_samples",
        ])
        .await;
        let analytics = Tab {
            env: &env,
            kind: DbKind::Postgres,
            sid: sid.clone(),
            at: TableRef {
                database: database.clone(),
                schema: Some("analytics".into()),
                name: String::new(),
            },
        };
        analytics.samples_unchanged(&["events"]).await;

        scenario(&tab, &s).await;

        // Arrays, serial, enum types, expression and partial indexes, INCLUDE.
        tab.sql(&format!(
            "CREATE TYPE public.{enum_type} AS ENUM ('ok', 'meh')"
        ))
        .await;
        let name = format!("design_test_{s}_pg");
        let mut tags = col("new:tags", "tags", "text");
        tags.array = true;
        tags.default = Some(DefaultValue::Value("{}".into()));
        let mut n = col("new:n", "n", "bigint");
        n.auto = Some(AutoKind::Serial);
        n.nullable = false;
        let mood = col("new:mood", "mood", &enum_type);
        let mut email = col("new:email", "email", "text");
        email.collation = Some("C".into());
        let t = TableDesign {
            name: name.clone(),
            columns: vec![n, tags, mood, email],
            primary_key: Some(PrimaryKey {
                name: None,
                columns: vec!["new:n".into()],
                inline: false,
            }),
            indexes: vec![
                Index {
                    id: "new:i1".into(),
                    name: format!("{name}_lower"),
                    parts: vec![IndexPart {
                        expression: Some("lower(email)".into()),
                        ..Default::default()
                    }],
                    where_clause: Some("email IS NOT NULL".into()),
                    include: vec!["new:mood".into()],
                    ..Default::default()
                },
                Index {
                    id: "new:i2".into(),
                    name: format!("{name}_tags"),
                    method: Some("gin".into()),
                    parts: vec![IndexPart {
                        column: Some("new:tags".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let back = tab.save(None, &t).await;
        let n = by_name(&back, "n");
        assert_eq!(n.auto, Some(AutoKind::Serial));
        assert!(by_name(&back, "tags").array);
        assert_eq!(
            by_name(&back, "tags").default,
            Some(DefaultValue::Value("{}".into()))
        );
        assert_eq!(by_name(&back, "mood").data_type, enum_type);
        assert_eq!(by_name(&back, "email").collation.as_deref(), Some("C"));
        let lower = back
            .indexes
            .iter()
            .find(|i| i.name.ends_with("_lower"))
            .unwrap();
        assert_eq!(lower.parts[0].expression.as_deref(), Some("lower(email)"));
        assert_eq!(lower.include.len(), 1);
        assert!(lower.where_clause.is_some());
        assert_eq!(
            back.indexes
                .iter()
                .find(|i| i.name.ends_with("_tags"))
                .unwrap()
                .method
                .as_deref(),
            Some("gin")
        );
        tab.sql(&format!("INSERT INTO public.{name} (tags, mood, email) VALUES ('{{a}}', 'ok', '12'), ('{{}}', 'meh', 'x')")).await;

        // text → integer has no automatic cast: USING is required.
        let mut e = back.clone();
        by_name_mut(&mut e, "email").data_type = "integer".into();
        by_name_mut(&mut e, "email").collation = None;
        // lower(email) cannot index an integer: the index goes in the same change.
        e.indexes.retain(|i| !i.name.ends_with("_lower"));
        let plan = tab.plan(Some(&back), &e).await;
        assert_eq!(plan.needs_using.len(), 1, "{:?}", plan.needs_using);
        assert!(!plan.errors.is_empty());
        let checks = precheck_in(&env.state, &tab.sid, &tab.request(Some(&back), &e))
            .await
            .unwrap();
        assert!(
            checks
                .iter()
                .any(|c| c.count == 1 && c.problem.contains("整数")),
            "{checks:?}"
        );
        let mut req = tab.request(Some(&back), &e);
        let email_id = by_name(&back, "email").id.clone();
        req.using.insert(
            email_id,
            "CASE WHEN email ~ '^[0-9]+$' THEN email::integer END".into(),
        );
        let saved = apply_in(&env.state, &tab.sid, &req).await.unwrap();
        assert!(saved.outcome.ok, "{:?}", saved.outcome.error);
        assert_eq!(
            tab.value(&format!("SELECT count(email) FROM public.{name}"))
                .await,
            "1"
        );

        // A failure halfway: everything rolls back.
        let (now, _) = tab.load(&name).await;
        let mut e = now.clone();
        e.columns.push(col("new:z", "z", "text"));
        e.checks.push(Check {
            id: "new:bad".into(),
            name: format!("{name}_bad"),
            expression: "n < 0".into(),
        });
        let saved = apply_in(&env.state, &tab.sid, &tab.request(Some(&now), &e))
            .await
            .unwrap();
        assert!(!saved.outcome.ok && saved.outcome.rolled_back);
        assert!(
            saved
                .outcome
                .steps
                .iter()
                .any(|s| s.status == StepStatus::RolledBack && s.sql.contains("ADD COLUMN")),
            "{:?}",
            saved.outcome.steps
        );
        let (after, _) = tab.load(&name).await;
        assert_eq!(after, now, "nothing changed");
        assert_eq!(
            tab.value("SELECT 1").await,
            "1",
            "the session works after the rollback"
        );

        // CREATE INDEX CONCURRENTLY runs after the commit.
        let mut e = after.clone();
        e.indexes.push(Index {
            id: "new:cc".into(),
            name: format!("{name}_cc"),
            parts: vec![IndexPart {
                column: Some(by_name(&after, "mood").id.clone()),
                ..Default::default()
            }],
            concurrently: true,
            ..Default::default()
        });
        e.comment = Some("x".into());
        let plan = tab.plan(Some(&after), &e).await;
        assert_eq!(plan.statements.last().unwrap().role, Role::AfterCommit);
        let back = tab.save(Some(&after), &e).await;
        assert!(back.indexes.iter().any(|i| i.name.ends_with("_cc")));

        // Sidebar: copy with data keeps the rows and gets its own sequence.
        let src = tab.table(&name);
        op_run_in(
            &env.state,
            &id,
            &src,
            &TableOp::Copy {
                new_name: format!("{name}_copy"),
                with_data: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            tab.value(&format!("SELECT count(*) FROM public.{name}_copy"))
                .await,
            "2"
        );
        tab.sql(&format!(
            "INSERT INTO public.{name}_copy (tags) VALUES ('{{}}')"
        ))
        .await;
        let copy = tab.table(&format!("{name}_copy"));
        op_run_in(&env.state, &id, &copy, &TableOp::Drop)
            .await
            .unwrap();
        assert!(history(&env).await.iter().any(|h| h.contains("ADD COLUMN")));
    };
    let cleanup = async {
        for t in [
            format!("design_test_{s}_pg_copy"),
            format!("design_test_{s}_pg"),
            format!("design_test_{s}_main"),
            format!("design_test_{s}_parent"),
        ] {
            let _ = execute_in(
                &env.state,
                &sid,
                format!("DROP TABLE IF EXISTS public.\"{t}\" CASCADE"),
                None,
                false,
                None,
            )
            .await;
        }
        let _ = execute_in(
            &env.state,
            &sid,
            format!("DROP TYPE IF EXISTS public.\"{enum_type}\""),
            None,
            false,
            None,
        )
        .await;
        let _ = env.state.close_session(&sid).await;
    };
    with_cleanup(body, cleanup).await;
}

/// Each column of a PostgreSQL table as `name type [NOT NULL] [DEFAULT …]`, from the catalog.
async fn pg_columns(tab: &Tab<'_>, name: &str) -> Vec<String> {
    tab.sql(&format!(
        "SELECT a.attname || ' ' || format_type(a.atttypid, a.atttypmod) || CASE WHEN a.attnotnull THEN ' NOT NULL' ELSE '' END \
         || coalesce(' DEFAULT ' || pg_get_expr(d.adbin, d.adrelid), '') \
         FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         WHERE a.attrelid = 'public.\"{name}\"'::regclass AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
    ))
    .await
    .into_iter()
    .map(|r| match &r[0] {
        Cell::Text(t) => t.clone(),
        other => panic!("{other:?}"),
    })
    .collect()
}

/// Unchanged columns are not touched: no statement names them, and their type, NULL and
/// default (numbers, strings, expressions, a sequence) read the same afterwards. A changed
/// column keeps its default too.
#[tokio::test]
async fn postgres_alter_keeps_other_columns() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let database = cfg.database.clone().unwrap_or_default();
    let env = env();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    let sid = env.state.open_session(&id, None).await.unwrap();
    let name = format!("design_test_{}_dflt", suffix());
    let tab = Tab {
        env: &env,
        kind: DbKind::Postgres,
        sid: sid.clone(),
        at: TableRef {
            database,
            schema: Some("public".into()),
            name: String::new(),
        },
    };
    let body = async {
        tab.sql(&format!(
            "CREATE TABLE public.\"{name}\" (
               id serial PRIMARY KEY,
               n_int integer NOT NULL DEFAULT 0,
               n_neg integer DEFAULT -1,
               n_num numeric(10,2) DEFAULT 1.50,
               s_text text DEFAULT 'it''s',
               s_empty varchar(10) NOT NULL DEFAULT '',
               s_num text DEFAULT '0',
               b_bool boolean DEFAULT true,
               t_now timestamptz DEFAULT now(),
               t_cur timestamp DEFAULT CURRENT_TIMESTAMP,
               t_date date DEFAULT CURRENT_DATE,
               arr text[] DEFAULT '{{}}',
               e_expr text DEFAULT ('a' || 'b'),
               iv interval DEFAULT '1 day',
               amount integer DEFAULT 0,
               note text
             )"
        ))
        .await;
        let before = pg_columns(&tab, &name).await;
        let (t, _) = tab.load(&name).await;
        let mut e = t.clone();
        by_name_mut(&mut e, "amount").data_type = "bigint".into();
        let note = by_name_mut(&mut e, "note");
        note.data_type = "varchar".into();
        note.length = Some("100".into());
        let plan = tab.plan(Some(&t), &e).await;
        for c in t
            .columns
            .iter()
            .filter(|c| c.name != "amount" && c.name != "note")
        {
            let quoted = format!("\"{}\"", c.name);
            assert!(
                !plan.statements.iter().any(|st| st.sql.contains(&quoted)),
                "{} is not touched: {:?}",
                c.name,
                plan.statements
            );
        }
        tab.save(Some(&t), &e).await;
        let after = pg_columns(&tab, &name).await;
        let others = |v: &[String]| {
            v.iter()
                .filter(|c| !c.starts_with("amount ") && !c.starts_with("note "))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(others(&before), others(&after));
        assert!(
            before
                .iter()
                .any(|c| c.starts_with("id integer NOT NULL DEFAULT nextval(")),
            "{before:?}"
        );
        assert!(
            after.contains(&"amount bigint DEFAULT 0".to_owned()),
            "{after:?}"
        );
        assert!(
            after.contains(&"note character varying(100)".to_owned()),
            "{after:?}"
        );
    };
    let cleanup = async {
        let _ = execute_in(
            &env.state,
            &sid,
            format!("DROP TABLE IF EXISTS public.\"{name}\""),
            None,
            false,
            None,
        )
        .await;
        let _ = env.state.close_session(&sid).await;
    };
    with_cleanup(body, cleanup).await;
}

// ---------------------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mysql_design() {
    let Some((cfg, pw)) = mysql_from_env() else {
        eprintln!("TEST_MYSQL_URL not set; skipping");
        return;
    };
    let database = cfg.database.clone().unwrap_or_default();
    let env = env();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    let sid = env.state.open_session(&id, None).await.unwrap();
    let s = suffix();
    let tab = Tab {
        env: &env,
        kind: DbKind::Mysql,
        sid: sid.clone(),
        at: TableRef {
            database: database.clone(),
            schema: None,
            name: String::new(),
        },
    };
    let body = async {
        tab.samples_unchanged(&[
            "customers",
            "products",
            "orders",
            "order_items",
            "type_samples",
        ])
        .await;
        let inventory = Tab {
            env: &env,
            kind: DbKind::Mysql,
            sid: sid.clone(),
            at: TableRef {
                database: "inventory".into(),
                schema: None,
                name: String::new(),
            },
        };
        inventory
            .samples_unchanged(&["stock_levels", "warehouses"])
            .await;

        scenario(&tab, &s).await;

        // MySQL extras: UNSIGNED, ENUM, charset / collation, ON UPDATE, FULLTEXT, prefix,
        // column order.
        let name = format!("design_test_{s}_my");
        let mut id_col = col("new:id", "id", "bigint");
        id_col.unsigned = true;
        id_col.auto = Some(AutoKind::Increment);
        id_col.nullable = false;
        let mut kind_col = col("new:kind", "kind", "enum");
        kind_col.values = vec!["a".into(), "it's".into()];
        kind_col.default = Some(DefaultValue::Value("a".into()));
        let mut title = col("new:title", "title", "varchar");
        title.length = Some("200".into());
        title.charset = Some("utf8mb4".into());
        title.collation = Some("utf8mb4_bin".into());
        let mut updated = col("new:upd", "updated_at", "timestamp");
        updated.default = Some(DefaultValue::Expression("CURRENT_TIMESTAMP".into()));
        updated.on_update = Some("CURRENT_TIMESTAMP".into());
        let body_col = col("new:body", "body", "text");
        let t = TableDesign {
            name: name.clone(),
            columns: vec![id_col, kind_col, title, updated, body_col],
            primary_key: Some(PrimaryKey {
                name: None,
                columns: vec!["new:id".into()],
                inline: false,
            }),
            indexes: vec![
                Index {
                    id: "new:ft".into(),
                    name: "ft_body".into(),
                    kind: IndexKind::Fulltext,
                    parts: vec![IndexPart {
                        column: Some("new:body".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                Index {
                    id: "new:px".into(),
                    name: "title_prefix".into(),
                    parts: vec![IndexPart {
                        column: Some("new:title".into()),
                        prefix: Some(10),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            options: TableOptions {
                engine: Some("InnoDB".into()),
                auto_increment: Some("1000".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let back = tab.save(None, &t).await;
        let idc = by_name(&back, "id");
        assert!(idc.unsigned && idc.auto == Some(AutoKind::Increment));
        assert_eq!(by_name(&back, "kind").values, ["a", "it's"]);
        assert_eq!(
            by_name(&back, "title").collation.as_deref(),
            Some("utf8mb4_bin")
        );
        assert_eq!(
            by_name(&back, "updated_at").on_update.as_deref(),
            Some("CURRENT_TIMESTAMP")
        );
        assert!(back.indexes.iter().any(|i| i.kind == IndexKind::Fulltext));
        assert_eq!(
            back.indexes
                .iter()
                .find(|i| i.name == "title_prefix")
                .unwrap()
                .parts[0]
                .prefix,
            Some(10)
        );
        tab.sql(&format!(
            "INSERT INTO `{name}` (kind, title, body) VALUES ('it''s', 't', 'b')"
        ))
        .await;
        assert_eq!(tab.value(&format!("SELECT id FROM `{name}`")).await, "1000");

        // Move a column: MODIFY … AFTER; append an ENUM member: INSTANT.
        let mut e = back.clone();
        let body_c = e.columns.pop().unwrap();
        e.columns.insert(1, body_c);
        by_name_mut(&mut e, "kind").values.push("c".into());
        let back2 = tab.save(Some(&back), &e).await;
        assert_eq!(back2.columns[1].name, "body");
        assert_eq!(
            tab.value(&format!("SELECT kind FROM `{name}`")).await,
            "it's"
        );

        // A failure halfway: what ran stays, the rest is reported as not run.
        let mut e = back2.clone();
        e.columns.push(col("new:z", "z", "int"));
        e.checks.push(Check {
            id: "new:bad".into(),
            name: format!("{name}_bad"),
            expression: "id < 0".into(),
        });
        e.comment = Some("never".into());
        let saved = apply_in(&env.state, &tab.sid, &tab.request(Some(&back2), &e))
            .await
            .unwrap();
        let o = &saved.outcome;
        assert!(!o.ok && !o.rolled_back);
        assert_eq!(
            o.steps
                .iter()
                .find(|s| s.sql.contains("ADD COLUMN"))
                .unwrap()
                .status,
            StepStatus::Done,
            "{:?}",
            o.steps
        );
        assert_eq!(
            o.steps
                .iter()
                .find(|s| s.sql.contains("CHECK"))
                .unwrap()
                .status,
            StepStatus::Failed
        );
        assert_eq!(
            o.steps
                .iter()
                .find(|s| s.sql.contains("COMMENT"))
                .unwrap()
                .status,
            StepStatus::NotRun
        );
        let (now, _) = tab.load(&name).await;
        assert!(
            now.columns.iter().any(|c| c.name == "z"),
            "the ADD COLUMN stayed"
        );
        assert!(now.checks.is_empty());

        // Sidebar: copy (structure and data), empty, rename, drop.
        let src = tab.table(&name);
        op_run_in(
            &env.state,
            &id,
            &src,
            &TableOp::Copy {
                new_name: format!("{name}_copy"),
                with_data: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            tab.value(&format!("SELECT count(*) FROM `{name}_copy`"))
                .await,
            "1"
        );
        let copy = tab.table(&format!("{name}_copy"));
        op_run_in(&env.state, &id, &copy, &TableOp::Truncate)
            .await
            .unwrap();
        assert_eq!(
            tab.value(&format!("SELECT count(*) FROM `{name}_copy`"))
                .await,
            "0"
        );
        op_run_in(
            &env.state,
            &id,
            &copy,
            &TableOp::Rename {
                new_name: format!("{name}_c2"),
            },
        )
        .await
        .unwrap();
        op_run_in(
            &env.state,
            &id,
            &tab.table(&format!("{name}_c2")),
            &TableOp::Drop,
        )
        .await
        .unwrap();
    };
    let cleanup = async {
        let _ = execute_in(
            &env.state,
            &sid,
            "SET FOREIGN_KEY_CHECKS = 0".into(),
            None,
            false,
            None,
        )
        .await;
        for t in [
            format!("design_test_{s}_my_copy"),
            format!("design_test_{s}_my_c2"),
            format!("design_test_{s}_my"),
            format!("design_test_{s}_main"),
            format!("design_test_{s}_parent"),
        ] {
            let _ = execute_in(
                &env.state,
                &sid,
                format!("DROP TABLE IF EXISTS `{database}`.`{t}`"),
                None,
                false,
                None,
            )
            .await;
        }
        let _ = env.state.close_session(&sid).await;
    };
    with_cleanup(body, cleanup).await;
}

/// Each column's line in MySQL's SHOW CREATE TABLE, sorted by name.
async fn mysql_columns(tab: &Tab<'_>, name: &str) -> Vec<String> {
    let rows = tab.sql(&format!("SHOW CREATE TABLE `{name}`")).await;
    let Some(Cell::Text(ddl)) = rows.first().and_then(|r| r.get(1)).cloned() else {
        panic!("{rows:?}")
    };
    let mut cols: Vec<String> = ddl
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('`'))
        .map(|l| l.trim_end_matches(',').to_owned())
        .collect();
    cols.sort();
    cols
}

/// A column that only moves is written again whole (`MODIFY COLUMN … AFTER`): its default
/// (numbers, strings, expressions, `ON UPDATE`) comes back as it was. Reversing the columns
/// moves nearly all of them. Then a default set on and dropped from a TEXT column.
#[tokio::test]
async fn mysql_moved_columns_keep_defaults() {
    let Some((cfg, pw)) = mysql_from_env() else {
        eprintln!("TEST_MYSQL_URL not set; skipping");
        return;
    };
    let database = cfg.database.clone().unwrap_or_default();
    let env = env();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    let sid = env.state.open_session(&id, None).await.unwrap();
    let name = format!("design_test_{}_dflt", suffix());
    let tab = Tab {
        env: &env,
        kind: DbKind::Mysql,
        sid: sid.clone(),
        at: TableRef {
            database: database.clone(),
            schema: None,
            name: String::new(),
        },
    };
    let body = async {
        tab.sql(&format!(
            "CREATE TABLE `{name}` (
               id int NOT NULL AUTO_INCREMENT PRIMARY KEY,
               n_int int NOT NULL DEFAULT 0,
               n_neg int DEFAULT -1,
               n_dec decimal(10,2) DEFAULT 1.50,
               n_dbl double DEFAULT 1e3,
               s_str varchar(20) DEFAULT 'it''s',
               s_empty varchar(10) NOT NULL DEFAULT '',
               s_num varchar(10) DEFAULT '0',
               s_bs varchar(10) DEFAULT 'a\\\\b',
               e_enum enum('a','b') DEFAULT 'b',
               b_bit bit(1) DEFAULT b'1',
               b_bool tinyint(1) DEFAULT 1,
               t_cur datetime DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
               t_ts timestamp(3) NULL DEFAULT CURRENT_TIMESTAMP(3),
               t_date date DEFAULT (curdate()),
               u varchar(36) DEFAULT (uuid()),
               s_expr varchar(40) DEFAULT (concat('it''s ', 'a\\\\b')),
               j json DEFAULT (json_array()),
               x_text text DEFAULT ('abc'),
               note varchar(20)
             )"
        ))
        .await;
        let before = mysql_columns(&tab, &name).await;
        let (t, _) = tab.load(&name).await;
        let mut e = t.clone();
        e.columns.reverse();
        by_name_mut(&mut e, "note").length = Some("40".into());
        let plan = tab.plan(Some(&t), &e).await;
        let modified = plan
            .statements
            .iter()
            .map(|s| s.sql.matches("MODIFY COLUMN").count())
            .sum::<usize>();
        assert!(modified >= e.columns.len() - 2, "{:?}", plan.statements);
        let back = tab.save(Some(&t), &e).await;
        assert_eq!(back.columns.first().map(|c| c.name.as_str()), Some("note"));
        let after = mysql_columns(&tab, &name).await;
        let others = |v: &[String]| {
            v.iter()
                .filter(|c| !c.starts_with("`note`"))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(others(&before), others(&after));
        assert!(
            after.iter().any(|c| c.starts_with("`note` varchar(40)")),
            "{after:?}"
        );

        // A new default on TEXT: MySQL takes it only in parentheses, through MODIFY COLUMN.
        let mut e = back.clone();
        by_name_mut(&mut e, "x_text").default = Some(DefaultValue::Value("it's".into()));
        let t = tab.save(Some(&back), &e).await;
        assert_eq!(
            by_name(&t, "x_text").default,
            Some(DefaultValue::Expression("'it\\'s'".into())),
            "read back as written: ('it\\'s')"
        );
        assert!(
            mysql_columns(&tab, &name)
                .await
                .iter()
                .any(|c| c.starts_with("`x_text` text") && c.contains("DEFAULT (")),
            "{:?}",
            mysql_columns(&tab, &name).await
        );
        let mut e = t.clone();
        by_name_mut(&mut e, "x_text").default = None;
        let t = tab.save(Some(&t), &e).await;
        assert_eq!(by_name(&t, "x_text").default, None);
    };
    let cleanup = async {
        let _ = execute_in(
            &env.state,
            &sid,
            format!("DROP TABLE IF EXISTS `{database}`.`{name}`"),
            None,
            false,
            None,
        )
        .await;
        let _ = env.state.close_session(&sid).await;
    };
    with_cleanup(body, cleanup).await;
}
