//! ER diagram models read from real databases, through the command the UI calls
//! (`commands::er::er_model_in`): a set of tables with every kind of foreign key —
//! mandatory and optional one-to-many, one-to-one through a unique column and through the
//! primary key, composite, self-referencing, ON DELETE / ON UPDATE actions — plus a column
//! without a declared key that the name rules guess, comments, and keys that leave the
//! schema (PostgreSQL schemas, MySQL databases). The model read back must say exactly that.
//!
//! SQLite always runs (on a fresh file and on a copy of `examples/sample.sqlite`, which is
//! checked unchanged). PostgreSQL runs with `TEST_PG_URL`, MySQL with `TEST_MYSQL_URL`.
//! PostgreSQL works in two schemas `er_test_<random>` / `er_test_<random>_b`, MySQL in
//! tables `er_test_<random>_…` (and one in `inventory`, or `TEST_MYSQL_OTHER_DB`); all are
//! dropped at the end, also when an assertion fails.
//!
//! `er_perf_pg_300_tables` (ignored; run with `--ignored`) builds 300 tables with foreign keys
//! in a schema of their own and prints how long reading the model takes.

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use futures_util::FutureExt;

use db_client_lib::commands::er::er_model_in;
use db_client_lib::commands::query::execute_in;
use db_client_lib::design::model::FkAction;
use db_client_lib::drivers::DbKind;
use db_client_lib::er::model::{ErModel, ErTable, Relation, TableKey};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;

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
    let dir = std::env::temp_dir().join(format!("dbclient-er-{}", uuid::Uuid::new_v4()));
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
        name: format!("{kind:?} er test"),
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

async fn connect(env: &Env, cfg: ConnectionConfig, pw: Option<String>) -> (String, String) {
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    let sid = env.state.open_session(&id, None).await.unwrap();
    (id, sid)
}

async fn sql(env: &Env, sid: &str, sql: &str) {
    execute_in(&env.state, sid, sql.to_owned(), None, false, None)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e} {:?}", e.detail));
}

fn table<'a>(m: &'a ErModel, schema: Option<&str>, name: &str) -> &'a ErTable {
    m.table(&TableKey::new(schema, name)).unwrap_or_else(|| {
        panic!(
            "no table {schema:?}.{name} in {:?}",
            m.tables.iter().map(|t| t.key.display()).collect::<Vec<_>>()
        )
    })
}

fn rel<'a>(m: &'a ErModel, name: &str) -> &'a Relation {
    m.relations
        .iter()
        .find(|r| r.name == name)
        .unwrap_or_else(|| {
            panic!(
                "no relation {name} in {:?}",
                m.relations.iter().map(|r| &r.name).collect::<Vec<_>>()
            )
        })
}

fn cols(c: &[&str]) -> Vec<String> {
    c.iter().map(|s| s.to_string()).collect()
}

/// The relations every dialect's test set declares (table names without their prefix).
fn check_common(m: &ErModel, schema: Option<&str>, p: &str, comments: bool) {
    let t = |n: &str| TableKey::new(schema, &format!("{p}{n}"));

    let r = rel(m, &format!("{p}fk_orders_customer"));
    assert_eq!((&r.from, &r.to), (&t("orders"), &t("customers")));
    assert_eq!(
        (r.from_columns.clone(), r.to_columns.clone()),
        (cols(&["customer_id"]), cols(&["id"]))
    );
    assert!(
        !r.one_to_one && !r.optional,
        "orders → customers: mandatory one-to-many"
    );
    assert_eq!(
        (r.on_delete, r.on_update),
        (FkAction::Restrict, FkAction::Cascade)
    );

    let r = rel(m, &format!("{p}fk_profile_customer"));
    assert!(
        r.one_to_one && !r.optional,
        "unique NOT NULL column: mandatory one-to-one"
    );
    assert_eq!(r.on_delete, FkAction::Cascade);

    let r = rel(m, &format!("{p}fk_passport_customer"));
    assert!(
        r.one_to_one && r.optional,
        "unique nullable column: optional one-to-one"
    );
    assert_eq!(r.on_delete, FkAction::SetNull);

    let r = rel(m, &format!("{p}fk_settings_customer"));
    assert!(
        r.one_to_one && !r.optional,
        "the whole primary key: one-to-one"
    );

    let r = rel(m, &format!("{p}fk_events_shipment"));
    assert_eq!(r.from_columns, cols(&["order_id", "seq"]));
    assert_eq!(r.to_columns, cols(&["order_id", "seq"]));
    assert_eq!(r.to, t("shipments"));
    assert!(
        !r.one_to_one && r.optional,
        "composite key with a nullable column: optional one-to-many"
    );

    let r = rel(m, &format!("{p}fk_category_parent"));
    assert!(r.self_reference() && r.optional);
    assert_eq!(r.from, t("categories"));

    // Column badges and comments.
    let customers = table(m, schema, &format!("{p}customers"));
    assert_eq!(customers.primary_key, cols(&["id"]));
    let email = customers.column("email").unwrap();
    assert!(email.unique && !email.nullable && !email.pk);
    if comments {
        assert_eq!(customers.comment.as_deref(), Some("客户"));
        assert_eq!(email.comment.as_deref(), Some("登录邮箱"));
    }
    let orders = table(m, schema, &format!("{p}orders"));
    assert!(orders.column("customer_id").unwrap().fk);
    assert!(orders.column("id").unwrap().pk);
    let shipments = table(m, schema, &format!("{p}shipments"));
    assert_eq!(shipments.primary_key, cols(&["order_id", "seq"]));

    // products.category_id has no declared key: guessed.
    let guess = m
        .inferred
        .iter()
        .find(|r| r.from == t("products") && r.from_columns == cols(&["category_id"]))
        .unwrap_or_else(|| {
            panic!(
                "no guess for products.category_id: {:?}",
                m.inferred.iter().map(|r| &r.id).collect::<Vec<_>>()
            )
        });
    assert_eq!(guess.to, t("categories"));
    assert_eq!(guess.to_columns, cols(&["id"]));
    assert!(guess.inferred && !guess.optional);
    // Declared keys are never guessed again.
    assert!(!m
        .inferred
        .iter()
        .any(|r| r.from == t("orders") && r.from_columns == cols(&["customer_id"])));

    // Links (JOIN completion, 跳到关联行): the declared keys only, guesses are not links.
    let links = db_client_lib::er::links::links(m, &Default::default());
    assert_eq!(links.len(), m.relations.len());
    let l = links
        .iter()
        .find(|l| l.name == format!("{p}fk_orders_customer"))
        .unwrap();
    assert_eq!(
        (&l.from, &l.to, l.is_virtual),
        (&t("orders"), &t("customers"), false)
    );
    assert!(!links
        .iter()
        .any(|l| l.from == t("products") && l.from_columns == cols(&["category_id"])));
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn postgres_model() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set: skipping");
        return;
    };
    let env = env();
    let database = cfg.database.clone().unwrap_or_else(|| "postgres".into());
    let (id, sid) = connect(&env, cfg, pw).await;
    let a = format!("er_test_{}", suffix());
    let b = format!("{a}_b");
    let body = async {
        sql(
            &env,
            &sid,
            &format!(
                "CREATE SCHEMA {a}; CREATE SCHEMA {b};
                 CREATE TABLE {b}.regions (id serial PRIMARY KEY, name text);
                 CREATE TABLE {a}.customers (id bigserial PRIMARY KEY, email text NOT NULL UNIQUE, name text);
                 COMMENT ON TABLE {a}.customers IS '客户';
                 COMMENT ON COLUMN {a}.customers.email IS '登录邮箱';
                 CREATE TABLE {a}.customer_profiles (id serial PRIMARY KEY, customer_id bigint NOT NULL UNIQUE,
                   CONSTRAINT fk_profile_customer FOREIGN KEY (customer_id) REFERENCES {a}.customers (id) ON DELETE CASCADE);
                 CREATE TABLE {a}.passports (id serial PRIMARY KEY, customer_id bigint UNIQUE,
                   CONSTRAINT fk_passport_customer FOREIGN KEY (customer_id) REFERENCES {a}.customers (id) ON DELETE SET NULL);
                 CREATE TABLE {a}.customer_settings (customer_id bigint PRIMARY KEY,
                   CONSTRAINT fk_settings_customer FOREIGN KEY (customer_id) REFERENCES {a}.customers (id));
                 CREATE TABLE {a}.orders (id bigserial PRIMARY KEY, customer_id bigint NOT NULL, region_id integer,
                   CONSTRAINT fk_orders_customer FOREIGN KEY (customer_id) REFERENCES {a}.customers (id) ON DELETE RESTRICT ON UPDATE CASCADE,
                   CONSTRAINT fk_orders_region FOREIGN KEY (region_id) REFERENCES {b}.regions (id));
                 CREATE TABLE {a}.shipments (order_id bigint NOT NULL REFERENCES {a}.orders (id), seq integer NOT NULL, PRIMARY KEY (order_id, seq));
                 CREATE TABLE {a}.shipment_events (id serial PRIMARY KEY, order_id bigint NOT NULL, seq integer,
                   CONSTRAINT fk_events_shipment FOREIGN KEY (order_id, seq) REFERENCES {a}.shipments (order_id, seq));
                 CREATE TABLE {a}.categories (id serial PRIMARY KEY, parent_id integer,
                   CONSTRAINT fk_category_parent FOREIGN KEY (parent_id) REFERENCES {a}.categories (id));
                 CREATE TABLE {a}.products (id serial PRIMARY KEY, category_id integer NOT NULL, name text);
                 CREATE UNIQUE INDEX products_name_uix ON {a}.products (name);
                 CREATE TABLE {b}.invoices (id serial PRIMARY KEY, order_id bigint NOT NULL,
                   CONSTRAINT fk_invoice_order FOREIGN KEY (order_id) REFERENCES {a}.orders (id));
                 CREATE VIEW {a}.v_orders AS SELECT * FROM {a}.orders;"
            ),
        )
        .await;

        let m = er_model_in(&env.state, &id, &database, Some(&a))
            .await
            .unwrap();
        assert_eq!(m.schema.as_deref(), Some(a.as_str()));
        check_common(&m, Some(&a), "", true);
        // The schema's own tables, then the two tables of the other schema a key reaches.
        let own: Vec<&str> = m
            .tables
            .iter()
            .filter(|t| !t.external)
            .map(|t| t.key.name.as_str())
            .collect();
        assert_eq!(
            own,
            [
                "categories",
                "customer_profiles",
                "customer_settings",
                "customers",
                "orders",
                "passports",
                "products",
                "shipment_events",
                "shipments"
            ]
        );
        let external: Vec<String> = m
            .tables
            .iter()
            .filter(|t| t.external)
            .map(|t| t.key.display())
            .collect();
        assert_eq!(external, [format!("{b}.invoices"), format!("{b}.regions")]);
        assert_eq!(
            table(&m, Some(&b), "regions").primary_key,
            cols(&["id"]),
            "external tables keep their keys"
        );
        // Cross-schema keys both ways.
        let r = rel(&m, "fk_orders_region");
        assert_eq!(r.to, TableKey::new(Some(&b), "regions"));
        assert!(r.optional);
        let r = rel(&m, "fk_invoice_order");
        assert_eq!(
            (&r.from, &r.to),
            (
                &TableKey::new(Some(&b), "invoices"),
                &TableKey::new(Some(&a), "orders")
            )
        );
        // A unique index that is not a constraint counts as a unique key.
        assert!(
            table(&m, Some(&a), "products")
                .column("name")
                .unwrap()
                .unique
        );
        assert!(
            m.notes.iter().any(|n| n.contains("1 个视图")),
            "{:?}",
            m.notes
        );

        // The whole database: both schemas, nothing external.
        let all = er_model_in(&env.state, &id, &database, None).await.unwrap();
        assert!(all.schema.is_none());
        assert!(!table(&all, Some(&b), "invoices").external);
        assert!(all.relations.iter().any(|r| r.name == "fk_invoice_order"));
        check_common(&all, Some(&a), "", true);
    };
    let cleanup = async {
        sql(
            &env,
            &sid,
            &format!("DROP SCHEMA IF EXISTS {a} CASCADE; DROP SCHEMA IF EXISTS {b} CASCADE"),
        )
        .await;
    };
    with_cleanup(body, cleanup).await;
}

/// 300 tables, each with one or two foreign keys to earlier ones; prints the time to read
/// the model.
#[tokio::test]
#[ignore]
async fn er_perf_pg_300_tables() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set: skipping");
        return;
    };
    let env = env();
    let database = cfg.database.clone().unwrap_or_else(|| "postgres".into());
    let (id, sid) = connect(&env, cfg, pw).await;
    let s = format!("er_perf_{}", suffix());
    let body = async {
        sql(&env, &sid, &format!("CREATE SCHEMA {s}")).await;
        let mut ddl = String::new();
        for i in 0..300 {
            let mut cols = String::from("id serial PRIMARY KEY, name text NOT NULL, created_at timestamptz DEFAULT now(), note text");
            if i > 0 {
                cols.push_str(&format!(
                    ", t{:03}_id integer NOT NULL REFERENCES {s}.t{:03} (id)",
                    (i - 1) / 2,
                    (i - 1) / 2
                ));
            }
            if i > 10 && i % 3 == 0 {
                cols.push_str(&format!(
                    ", ref_t{:03}_id integer REFERENCES {s}.t{:03} (id)",
                    i - 7,
                    i - 7
                ));
            }
            ddl.push_str(&format!("CREATE TABLE {s}.t{i:03} ({cols});\n"));
        }
        sql(&env, &sid, &ddl).await;
        // Warm the metadata connection, then time three reads.
        let _ = er_model_in(&env.state, &id, &database, Some(&s))
            .await
            .unwrap();
        let mut best = u128::MAX;
        let mut m = None;
        for _ in 0..3 {
            let t = Instant::now();
            m = Some(
                er_model_in(&env.state, &id, &database, Some(&s))
                    .await
                    .unwrap(),
            );
            best = best.min(t.elapsed().as_millis());
        }
        let m = m.unwrap();
        assert_eq!(m.tables.len(), 300);
        assert_eq!(
            m.relations.len(),
            299 + (11..300).filter(|i| i % 3 == 0).count()
        );
        println!(
            "er_perf: PostgreSQL, 300 tables, {} relations: model read in {best} ms",
            m.relations.len()
        );
    };
    let cleanup = async {
        sql(&env, &sid, &format!("DROP SCHEMA IF EXISTS {s} CASCADE")).await;
    };
    with_cleanup(body, cleanup).await;
}

// ---------------------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mysql_model() {
    let Some((cfg, pw)) = mysql_from_env() else {
        eprintln!("TEST_MYSQL_URL not set: skipping");
        return;
    };
    let env = env();
    let database = cfg.database.clone().unwrap();
    let other = std::env::var("TEST_MYSQL_OTHER_DB")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "inventory".into());
    let (id, sid) = connect(&env, cfg, pw).await;
    let p = format!("er_test_{}_", suffix());
    let tables = [
        "stock",
        "shipment_events",
        "shipments",
        "orders",
        "customer_settings",
        "passports",
        "customer_profiles",
        "products",
        "categories",
        "customers",
    ];
    let body = async {
        let setup = format!(
                "CREATE TABLE `{other}`.`{p}bins` (id INT PRIMARY KEY, label VARCHAR(20));
                 CREATE TABLE {p}customers (id BIGINT AUTO_INCREMENT PRIMARY KEY, email VARCHAR(120) NOT NULL UNIQUE COMMENT '登录邮箱', name TEXT) COMMENT '客户';
                 CREATE TABLE {p}customer_profiles (id INT AUTO_INCREMENT PRIMARY KEY, customer_id BIGINT NOT NULL UNIQUE,
                   CONSTRAINT {p}fk_profile_customer FOREIGN KEY (customer_id) REFERENCES {p}customers (id) ON DELETE CASCADE);
                 CREATE TABLE {p}passports (id INT AUTO_INCREMENT PRIMARY KEY, customer_id BIGINT NULL UNIQUE,
                   CONSTRAINT {p}fk_passport_customer FOREIGN KEY (customer_id) REFERENCES {p}customers (id) ON DELETE SET NULL);
                 CREATE TABLE {p}customer_settings (customer_id BIGINT PRIMARY KEY,
                   CONSTRAINT {p}fk_settings_customer FOREIGN KEY (customer_id) REFERENCES {p}customers (id));
                 CREATE TABLE {p}orders (id BIGINT AUTO_INCREMENT PRIMARY KEY, customer_id BIGINT NOT NULL,
                   CONSTRAINT {p}fk_orders_customer FOREIGN KEY (customer_id) REFERENCES {p}customers (id) ON DELETE RESTRICT ON UPDATE CASCADE);
                 CREATE TABLE {p}shipments (order_id BIGINT NOT NULL, seq INT NOT NULL, PRIMARY KEY (order_id, seq),
                   CONSTRAINT {p}fk_shipment_order FOREIGN KEY (order_id) REFERENCES {p}orders (id));
                 CREATE TABLE {p}shipment_events (id INT AUTO_INCREMENT PRIMARY KEY, order_id BIGINT NOT NULL, seq INT NULL,
                   CONSTRAINT {p}fk_events_shipment FOREIGN KEY (order_id, seq) REFERENCES {p}shipments (order_id, seq));
                 CREATE TABLE {p}categories (id INT AUTO_INCREMENT PRIMARY KEY, parent_id INT NULL,
                   CONSTRAINT {p}fk_category_parent FOREIGN KEY (parent_id) REFERENCES {p}categories (id));
                 CREATE TABLE {p}products (id INT AUTO_INCREMENT PRIMARY KEY, category_id INT NOT NULL, name VARCHAR(80));
                 CREATE TABLE {p}stock (id INT AUTO_INCREMENT PRIMARY KEY, bin_id INT NOT NULL,
                   CONSTRAINT {p}fk_stock_bin FOREIGN KEY (bin_id) REFERENCES `{other}`.`{p}bins` (id));"
            );
        for s in setup.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            sql(&env, &sid, s).await;
        }
        let m = er_model_in(&env.state, &id, &database, None).await.unwrap();
        assert!(m.schema.is_none());
        check_common(&m, None, &p, true);
        // The other database's table comes along, named with its database.
        let bins = table(&m, Some(&other), &format!("{p}bins"));
        assert!(bins.external);
        assert_eq!(bins.primary_key, cols(&["id"]));
        let r = rel(&m, &format!("{p}fk_stock_bin"));
        assert_eq!(r.to, TableKey::new(Some(&other), &format!("{p}bins")));
        assert!(!r.optional);
        // The sample tables of the database are there too, with their keys.
        let r = rel(&m, "fk_items_order");
        assert_eq!(r.to, TableKey::new(None, "orders"));
    };
    let cleanup = async {
        let mut drop = String::from("SET FOREIGN_KEY_CHECKS = 0;");
        for t in tables {
            drop.push_str(&format!(" DROP TABLE IF EXISTS {p}{t};"));
        }
        drop.push_str(&format!(
            " DROP TABLE IF EXISTS `{other}`.`{p}bins`; SET FOREIGN_KEY_CHECKS = 1;"
        ));
        for s in drop.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            sql(&env, &sid, s).await;
        }
    };
    with_cleanup(body, cleanup).await;
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn sqlite_model() {
    let env = env();
    let mut cfg = config(DbKind::Sqlite);
    let file = env.dir.join("er.sqlite");
    std::fs::write(&file, b"").unwrap();
    cfg.file_path = Some(file.display().to_string());
    let (id, sid) = connect(&env, cfg, None).await;
    for s in [
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, name TEXT)",
        "CREATE TABLE customer_profiles (id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL UNIQUE,
           CONSTRAINT fk_profile_customer FOREIGN KEY (customer_id) REFERENCES customers (id) ON DELETE CASCADE)",
        "CREATE TABLE passports (id INTEGER PRIMARY KEY, customer_id INTEGER UNIQUE CONSTRAINT fk_passport_customer REFERENCES customers (id) ON DELETE SET NULL)",
        "CREATE TABLE customer_settings (customer_id INTEGER NOT NULL PRIMARY KEY CONSTRAINT fk_settings_customer REFERENCES Customers)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL,
           CONSTRAINT fk_orders_customer FOREIGN KEY (customer_id) REFERENCES customers (id) ON DELETE RESTRICT ON UPDATE CASCADE)",
        "CREATE TABLE shipments (order_id INTEGER NOT NULL REFERENCES orders (id), seq INTEGER NOT NULL, PRIMARY KEY (order_id, seq))",
        "CREATE TABLE shipment_events (id INTEGER PRIMARY KEY, order_id INTEGER NOT NULL, seq INTEGER,
           CONSTRAINT fk_events_shipment FOREIGN KEY (order_id, seq) REFERENCES shipments (order_id, seq))",
        "CREATE TABLE categories (id INTEGER PRIMARY KEY, parent_id INTEGER, CONSTRAINT fk_category_parent FOREIGN KEY (parent_id) REFERENCES categories (id))",
        "CREATE TABLE products (id INTEGER PRIMARY KEY, category_id INTEGER NOT NULL, name TEXT)",
        "CREATE UNIQUE INDEX products_name_uix ON products (name)",
        "CREATE UNIQUE INDEX products_lower_uix ON products (lower(name))",
        "CREATE VIEW v_orders AS SELECT * FROM orders",
    ] {
        sql(&env, &sid, s).await;
    }
    let m = er_model_in(&env.state, &id, "main", None).await.unwrap();
    assert!(m
        .tables
        .iter()
        .all(|t| t.key.schema.is_none() && !t.external));
    check_common(&m, None, "", false);
    // `REFERENCES Customers` without columns: the table's key, the table's spelling.
    let r = rel(&m, "fk_settings_customer");
    assert_eq!(r.to, TableKey::new(None, "customers"));
    assert_eq!(r.to_columns, cols(&["id"]));
    // The unnamed key of shipments still gets a relation.
    let r = m
        .relations
        .iter()
        .find(|r| r.from.name == "shipments")
        .unwrap();
    assert!(r.name.is_empty() && r.id.starts_with("fk:shipments:#"));
    assert!(
        !r.optional && !r.one_to_one,
        "part of a composite key: not unique by itself"
    );
    // `id INTEGER PRIMARY KEY` is never NULL; an expression index is no unique key.
    assert!(!table(&m, None, "customers").column("id").unwrap().nullable);
    assert_eq!(table(&m, None, "products").uniques, vec![cols(&["name"])]);
    assert!(m.notes.iter().any(|n| n.contains("1 个视图")));
}

#[tokio::test]
async fn sqlite_sample_copy() {
    let env = env();
    let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
    let before = std::fs::read(&sample).unwrap();
    let db = env.dir.join("sample.sqlite");
    std::fs::copy(&sample, &db).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(db.display().to_string());
    let id = env.state.store.upsert(cfg).await.unwrap().id;

    let m = er_model_in(&env.state, &id, "main", None).await.unwrap();
    let names: Vec<&str> = m.tables.iter().map(|t| t.key.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "app_settings",
            "customers",
            "order_items",
            "orders",
            "products"
        ]
    );
    let pairs: Vec<String> = m
        .relations
        .iter()
        .map(|r| {
            format!(
                "{}.{} → {}.{}",
                r.from.name,
                r.from_columns.join(","),
                r.to.name,
                r.to_columns.join(",")
            )
        })
        .collect();
    assert_eq!(
        pairs,
        [
            "order_items.order_id → orders.id",
            "order_items.product_id → products.id",
            "orders.customer_id → customers.id"
        ]
    );
    assert!(m.relations.iter().all(|r| !r.optional && !r.one_to_one));
    assert_eq!(
        table(&m, None, "order_items").primary_key,
        cols(&["order_id", "product_id"])
    );
    assert!(m.notes.iter().any(|n| n.contains("2 个视图")));
    drop(env);
    assert_eq!(
        std::fs::read(&sample).unwrap(),
        before,
        "examples/sample.sqlite must not change"
    );
}

// ---- Virtual relations ------------------------------------------------------------------------

/// Tables without foreign keys; the column names suggest three relations. The suggestions are
/// confirmed as virtual relations (app data), edited, reloaded, one is deleted; the database
/// still declares no foreign key afterwards and the guessed ones are unchanged.
async fn virtual_relations_on(
    env: &Env,
    id: &str,
    sid: &str,
    database: &str,
    schema: Option<&str>,
    p: &str,
) {
    use db_client_lib::store::virtual_relations::{VirtualRelation, VirtualRelations};
    let q = |t: &str| match schema {
        Some(s) => format!("{s}.{p}{t}"),
        None => format!("{p}{t}"),
    };
    for s in [
        format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, email VARCHAR(80))", q("users")),
        format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, name VARCHAR(80))", q("products")),
        format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, note VARCHAR(80))", q("orders")),
        format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, order_id INTEGER NOT NULL, product_id INTEGER, qty INTEGER)", q("order_items")),
    ] {
        sql(env, sid, &s).await;
    }
    let ours = |m: &ErModel, r: &Relation| m.table(&r.from).is_some() && r.from.name.starts_with(p);
    let m = er_model_in(&env.state, id, database, schema).await.unwrap();
    assert!(
        !m.relations.iter().any(|r| ours(&m, r)),
        "no declared foreign keys"
    );
    let mut guessed: Vec<String> = m
        .inferred
        .iter()
        .filter(|r| ours(&m, r))
        // MySQL's shared test database may have its own `orders` / `products`: an exact name
        // wins over a prefixed one, so compare without the prefix.
        .map(|r| {
            format!(
                "{}.{}>{}.{}",
                r.from.name.trim_start_matches(p),
                r.from_columns[0],
                r.to.name.trim_start_matches(p),
                r.to_columns[0]
            )
        })
        .collect();
    guessed.sort();
    assert_eq!(
        guessed,
        [
            "order_items.order_id>orders.id",
            "order_items.product_id>products.id",
            "orders.user_id>users.id"
        ]
    );

    // Confirm every suggestion.
    let dir = env.dir.join(format!("vrel-{p}"));
    let store = VirtualRelations::load(&dir);
    let mut set = Default::default();
    for r in m.inferred.iter().filter(|r| ours(&m, r)) {
        set = store
            .upsert(
                id,
                database,
                VirtualRelation {
                    from: r.from.clone(),
                    from_columns: r.from_columns.clone(),
                    to: r.to.clone(),
                    to_columns: r.to_columns.clone(),
                    ..Default::default()
                },
                1,
            )
            .unwrap();
    }
    assert_eq!(set.relations.len(), 3);
    // Every confirmed relation names columns that exist in the database.
    for v in &set.relations {
        let from = m.table(&v.from).unwrap();
        let to = m.table(&v.to).unwrap();
        assert!(v.from_columns.iter().all(|c| from.column(c).is_some()));
        assert!(v.to_columns.iter().all(|c| to.column(c).is_some()));
    }
    // Edit a note, delete one, reload from disk.
    let mut first = set.relations[0].clone();
    first.note = "订单属于用户".into();
    store.upsert(id, database, first.clone(), 2).unwrap();
    let gone = set.relations[2].id.clone();
    store.delete(id, database, &gone).unwrap();
    let again = VirtualRelations::load(&dir).get(id, database);
    assert_eq!(again.relations.len(), 2);
    assert_eq!(
        again
            .relations
            .iter()
            .find(|r| r.id == first.id)
            .unwrap()
            .note,
        "订单属于用户"
    );

    // Nothing reached the database: still no declared key, the same guesses.
    let after = er_model_in(&env.state, id, database, schema).await.unwrap();
    assert!(!after.relations.iter().any(|r| ours(&after, r)));
    assert_eq!(after.inferred.iter().filter(|r| ours(&after, r)).count(), 3);

    // The confirmed relations are links (JOIN completion, 跳到关联行), marked virtual.
    let links = db_client_lib::er::links::links(&after, &again);
    let mut ours_links: Vec<String> = links
        .iter()
        .filter(|l| l.from.name.starts_with(p) && after.table(&l.from).is_some())
        .map(|l| {
            assert!(l.is_virtual);
            format!(
                "{}.{}>{}.{}",
                l.from.name.trim_start_matches(p),
                l.from_columns[0],
                l.to.name.trim_start_matches(p),
                l.to_columns[0]
            )
        })
        .collect();
    ours_links.sort();
    let mut expected: Vec<String> = again
        .relations
        .iter()
        .map(|v| {
            format!(
                "{}.{}>{}.{}",
                v.from.name.trim_start_matches(p),
                v.from_columns[0],
                v.to.name.trim_start_matches(p),
                v.to_columns[0]
            )
        })
        .collect();
    expected.sort();
    assert_eq!(ours_links, expected);
    assert!(
        links.iter().any(|l| l.name == "订单属于用户"),
        "the note names the link"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn virtual_relations_sqlite() {
    let env = env();
    let mut cfg = config(DbKind::Sqlite);
    let file = env.dir.join("vrel.sqlite");
    std::fs::write(&file, b"").unwrap();
    cfg.file_path = Some(file.display().to_string());
    let (id, sid) = connect(&env, cfg, None).await;
    virtual_relations_on(&env, &id, &sid, "main", None, "").await;
    let fks: Vec<_> = ["orders", "order_items"]
        .iter()
        .map(|t| {
            let c = rusqlite::Connection::open(&file).unwrap();
            let n: i64 = c
                .query_row(
                    &format!("SELECT count(*) FROM pragma_foreign_key_list('{t}')"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            n
        })
        .collect();
    assert_eq!(fks, [0, 0], "the file has no foreign keys");
}

#[tokio::test]
async fn virtual_relations_postgres() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set: skipping");
        return;
    };
    let env = env();
    let database = cfg.database.clone().unwrap_or_else(|| "postgres".into());
    let (id, sid) = connect(&env, cfg, pw).await;
    let s = format!("vrel_test_{}", suffix());
    let body = async {
        sql(&env, &sid, &format!("CREATE SCHEMA {s}")).await;
        virtual_relations_on(&env, &id, &sid, &database, Some(&s), "").await;
    };
    let cleanup = async {
        sql(&env, &sid, &format!("DROP SCHEMA IF EXISTS {s} CASCADE")).await;
    };
    with_cleanup(body, cleanup).await;
}

#[tokio::test]
async fn virtual_relations_mysql() {
    let Some((cfg, pw)) = mysql_from_env() else {
        eprintln!("TEST_MYSQL_URL not set: skipping");
        return;
    };
    let env = env();
    let database = cfg.database.clone().unwrap();
    let (id, sid) = connect(&env, cfg, pw).await;
    let p = format!("vrel_test_{}_", suffix());
    let body = virtual_relations_on(&env, &id, &sid, &database, None, &p);
    let cleanup = async {
        for t in ["order_items", "orders", "products", "users"] {
            sql(&env, &sid, &format!("DROP TABLE IF EXISTS {p}{t}")).await;
        }
    };
    with_cleanup(body, cleanup).await;
}
