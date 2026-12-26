//! The catalog queries a backup sends ahead (1.15.1) against the way 1.15.0 asked them, one by
//! one (`backup::old_lookups`): the same plan (tables, rows, refusals, questions) and the same
//! record of every table, for every shape of table we know of, in and outside a transaction.
//! Also what `text_rows_many` promises: each statement its own answer, whatever fails.
#![cfg(debug_assertions)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::disallowed_methods)]

mod backup_common;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use backup_common::*;
use db_client_lib::backup::before::{self, GridRow, GridRows};
use db_client_lib::backup::capture::{self, Tbl};
use db_client_lib::backup::follow::Hit;
use db_client_lib::backup::{old_lookups, scope};
use db_client_lib::drivers::ahead::Ahead;
use db_client_lib::drivers::{DbKind, RelationalConnection, TxStatus};
use db_client_lib::transfer::value::XValue;

async fn rel(env: &Env, sid: &str) -> Arc<dyn RelationalConnection> {
    env.state.session(sid).await.unwrap().relational().unwrap().clone()
}

/// (name, the statements that make it). `@` is the test's own prefix.
type Shape = (&'static str, &'static [&'static str]);

/// Both servers.
const COMMON: &[Shape] = &[
    ("plain", &["CREATE TABLE @p (id int PRIMARY KEY, v int, w varchar(20) DEFAULT 'x')"]),
    ("no key", &["CREATE TABLE @p (id int, v int)"]),
    ("key of two columns", &["CREATE TABLE @p (id int, v int, PRIMARY KEY (id, v))"]),
    (
        "cascade, set null, restrict, no action",
        &[
            "CREATE TABLE @p (id int PRIMARY KEY, v int)",
            "CREATE TABLE @c1 (id int PRIMARY KEY, p int, FOREIGN KEY (p) REFERENCES @p (id) ON DELETE CASCADE ON UPDATE CASCADE)",
            "CREATE TABLE @c2 (id int PRIMARY KEY, p int, FOREIGN KEY (p) REFERENCES @p (id) ON DELETE SET NULL ON UPDATE SET NULL)",
            "CREATE TABLE @c3 (id int PRIMARY KEY, p int, FOREIGN KEY (p) REFERENCES @p (id) ON DELETE RESTRICT)",
            "CREATE TABLE @c4 (id int PRIMARY KEY, p int, FOREIGN KEY (p) REFERENCES @p (id))",
            "CREATE TABLE @g (id int PRIMARY KEY, c int, FOREIGN KEY (c) REFERENCES @c1 (id) ON DELETE CASCADE)",
        ],
    ),
    (
        "child without a key",
        &["CREATE TABLE @p (id int PRIMARY KEY, v int)", "CREATE TABLE @c1 (p int, FOREIGN KEY (p) REFERENCES @p (id) ON DELETE CASCADE ON UPDATE CASCADE)"],
    ),
    (
        "points at itself",
        &["CREATE TABLE @p (id int PRIMARY KEY, v int, up int, FOREIGN KEY (up) REFERENCES @p (id) ON DELETE CASCADE)"],
    ),
    (
        "a ring",
        &[
            "CREATE TABLE @p (id int PRIMARY KEY, v int)",
            "CREATE TABLE @c1 (id int PRIMARY KEY, p int, FOREIGN KEY (p) REFERENCES @p (id) ON DELETE CASCADE)",
            "ALTER TABLE @p ADD CONSTRAINT @ring FOREIGN KEY (v) REFERENCES @c1 (id) ON DELETE SET NULL",
        ],
    ),
    (
        "foreign key to a unique column",
        &[
            "CREATE TABLE @p (id int PRIMARY KEY, v int UNIQUE)",
            "CREATE TABLE @c1 (id int PRIMARY KEY, p int UNIQUE, FOREIGN KEY (p) REFERENCES @p (v) ON DELETE CASCADE ON UPDATE CASCADE)",
            "CREATE TABLE @g (id int PRIMARY KEY, c int, FOREIGN KEY (c) REFERENCES @c1 (p) ON UPDATE SET NULL)",
        ],
    ),
    ("index and view", &["CREATE TABLE @p (id int PRIMARY KEY, v int)", "CREATE INDEX @ix ON @p (v)", "CREATE VIEW @w AS SELECT id FROM @p", "CREATE VIEW @w2 AS SELECT id FROM @w"]),
];

const PG: &[Shape] = &[
    (
        "partitioned, a partition of its own partitions",
        &[
            "CREATE TABLE @p (id int PRIMARY KEY, v int) PARTITION BY RANGE (id)",
            "CREATE TABLE @p_1 PARTITION OF @p FOR VALUES FROM (0) TO (10)",
            "CREATE TABLE @p_2 PARTITION OF @p FOR VALUES FROM (10) TO (100) PARTITION BY RANGE (id)",
            "CREATE TABLE @p_2a PARTITION OF @p_2 FOR VALUES FROM (10) TO (50)",
            "CREATE TABLE @c1 (id int PRIMARY KEY, p int REFERENCES @p (id) ON DELETE CASCADE) PARTITION BY HASH (id)",
            "CREATE TABLE @c1_0 PARTITION OF @c1 FOR VALUES WITH (MODULUS 1, REMAINDER 0)",
        ],
    ),
    (
        "inherited",
        &[
            "CREATE TABLE @p (id int PRIMARY KEY, v int)",
            "CREATE TABLE @p_k (x int, PRIMARY KEY (id)) INHERITS (@p)",
            "CREATE TABLE @p_n (y int) INHERITS (@p)",
            "CREATE TABLE @c1 (id int PRIMARY KEY, p int REFERENCES @p_k (id) ON DELETE CASCADE)",
        ],
    ),
    (
        "row level security that applies",
        &[
            "CREATE TABLE @p (id int PRIMARY KEY, v int)",
            "CREATE TABLE @c1 (id int PRIMARY KEY, p int REFERENCES @p (id) ON DELETE CASCADE)",
            "ALTER TABLE @c1 ENABLE ROW LEVEL SECURITY",
            "ALTER TABLE @c1 FORCE ROW LEVEL SECURITY",
            "CREATE POLICY @pol ON @c1 USING (id = 1)",
        ],
    ),
    (
        "trigger, rule, sequences, identity, generated, grants",
        &[
            "CREATE TABLE @p (id serial PRIMARY KEY, v int, i int GENERATED ALWAYS AS IDENTITY, g int GENERATED ALWAYS AS (1 + 1) STORED, t text COLLATE \"C\" CHECK (t <> ''))",
            "CREATE FUNCTION @f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
            "CREATE TRIGGER @t BEFORE UPDATE ON @p FOR EACH ROW EXECUTE FUNCTION @f()",
            "CREATE RULE @r AS ON DELETE TO @p DO ALSO NOTHING",
            "GRANT SELECT ON @p TO PUBLIC",
            "CREATE MATERIALIZED VIEW @m AS SELECT id FROM @p",
            "GRANT SELECT ON @m TO PUBLIC",
            "COMMENT ON TABLE @p IS 'it''s; here'",
        ],
    ),
    ("odd names", &["CREATE TABLE \"@P;'x\" (\"i\"\"d\" int PRIMARY KEY, v int)", "CREATE TABLE @p (id int PRIMARY KEY, v int REFERENCES \"@P;'x\" (\"i\"\"d\") ON DELETE CASCADE)"]),
];

const MYSQL: &[Shape] = &[
    (
        "partitioned, generated, timestamps, trigger",
        &[
            "CREATE TABLE @p (id int PRIMARY KEY, v int, t timestamp NOT NULL DEFAULT '2020-01-01 00:00:00' ON UPDATE CURRENT_TIMESTAMP, g int AS (v + 1) STORED) PARTITION BY HASH (id) PARTITIONS 2",
            "CREATE TABLE @o (id int PRIMARY KEY AUTO_INCREMENT, v int, CHECK (v > 0)) AUTO_INCREMENT = 7 COMMENT 'it''s; here'",
            "CREATE TRIGGER @t AFTER UPDATE ON @p FOR EACH ROW INSERT INTO @o (v) VALUES (1)",
            "CREATE TRIGGER @u AFTER DELETE ON @o FOR EACH ROW SET @x = 1",
        ],
    ),
    ("odd names", &["CREATE TABLE `@P;'x` (`i``d` int PRIMARY KEY, v int)", "CREATE TABLE @p (id int PRIMARY KEY, v int, FOREIGN KEY (v) REFERENCES `@P;'x` (`i``d`) ON DELETE CASCADE)"]),
];

/// What is planned on every shape.
const STATEMENTS: &[&str] = &[
    "UPDATE @p SET v = 9 WHERE id = 1",
    "UPDATE @p SET id = id + 100 WHERE id = 1",
    "UPDATE @p SET v = 9",
    "UPDATE @p SET v = 9 WHERE nosuch = 1",
    "UPDATE @p SET v = 9 WHERE id = (SELECT 1 / 0)",
    "DELETE FROM @p WHERE id = 1",
    "DELETE FROM @p WHERE id > 0 AND v IS NULL",
    "DELETE FROM @p",
    "TRUNCATE TABLE @p",
    "DROP TABLE @p",
    "ALTER TABLE @p ADD COLUMN zz int",
    "INSERT INTO @p (id, v) VALUES (1, 2)",
    "DELETE FROM @nosuch WHERE id = 1",
    "DELETE FROM @c1 WHERE id = 1",
    "DROP TABLE @p, @c1",
    "DROP INDEX @ix",
];

/// The statements that end the caller's transaction on PostgreSQL when planned in it.
fn fails_inside(kind: DbKind, sql: &str) -> bool {
    kind == DbKind::Postgres && (sql.contains("nosuch =") || sql.contains("1 / 0"))
}

async fn every_shape(kind: DbKind, env: &Env, id: &str, db: &str) {
    let before = old_lookups::COMPARED.load(Ordering::Relaxed);
    let tab = env.tab(id).await;
    let conn = rel(env, &tab.sid).await;
    let limit = 100 * 1024 * 1024;
    let mut n = 0u64;
    for (i, (name, made)) in COMMON.iter().chain(if kind == DbKind::Postgres { PG } else { MYSQL }).enumerate() {
        let pre = format!("n1151b_{i}_");
        for s in *made {
            tab.ok(&s.replace("@x", "\u{1}").replace('@', &pre).replace('\u{1}', "@x")).await;
        }
        for tx in [false, true] {
            for s in STATEMENTS {
                let sql = s.replace('@', &pre);
                if tx && fails_inside(kind, s) {
                    // The plan needs a query that fails: the transaction ends either way, with
                    // the same answer.
                    let mut said = Vec::new();
                    for old in [false, true] {
                        conn.execute("BEGIN", 0).await.unwrap();
                        let sc = scope::analyze(kind, &sql);
                        let r = if old {
                            old_lookups::plan_scope(kind, &*conn, Some(db), sc, false, limit, false).await
                        } else {
                            before::plan_scope(kind, &*conn, Some(db), sc, false, limit, false).await
                        };
                        said.push(format!("{} {:?}", old_lookups::text_of(&r), conn.tx_status()));
                        conn.execute("ROLLBACK", 0).await.unwrap();
                    }
                    assert_eq!(said[0], said[1], "{name}: {sql}");
                    continue;
                }
                // A fresh session now and then: the first statement of one, in its own zone.
                if kind == DbKind::Mysql {
                    conn.execute(if n.is_multiple_of(2) { "SET time_zone = '+05:30'" } else { "SET time_zone = '+00:00'" }, 0).await.unwrap();
                }
                if tx {
                    conn.execute("BEGIN", 0).await.unwrap();
                }
                let sc = scope::analyze(kind, &sql);
                for counted in [false, true] {
                    let r = old_lookups::scope_both_ways(kind, &*conn, Some(db), sc.clone(), false, limit, counted).await;
                    if let (true, Ok(p)) = (n == 0, &r) {
                        assert!(p.job.is_some(), "{name}: {sql}: {p:?}");
                    }
                }
                n += 1;
                assert!(conn.tx_status() != TxStatus::Failed, "{name}: {sql} ended the transaction");
                if tx {
                    conn.execute("ROLLBACK", 0).await.unwrap();
                }
            }
            if tx {
                conn.execute("BEGIN", 0).await.unwrap();
            }
            let t = |name: &str| Tbl { database: db.to_owned(), schema: (kind == DbKind::Postgres).then(|| "public".to_owned()), name: name.to_owned() };
            for hit in [Hit::delete(), Hit::update(Some(vec!["v".into()])), Hit::update(Some(vec!["id".into()]))] {
                let new_key = hit.update.as_ref().and_then(|c| c.clone()).is_some_and(|c| c == ["id"]).then(|| vec![XValue::Int(50)]);
                let g = GridRows {
                    t: t(&format!("{pre}p")),
                    key: vec!["id".into()],
                    rows: vec![GridRow { key: vec![XValue::Int(1)], hit: hit.clone(), new_key }],
                    wanted: 1,
                    inserts: false,
                    zoned: false,
                };
                let _ = old_lookups::grid_both_ways(kind, &*conn, &g, limit, true).await;
                n += 1;
            }
            // Every table there is, alone and all of them asked about at once.
            let tables: Vec<Tbl> = capture::list_tables(&*conn, kind, db, Some("public")).await.unwrap().into_iter().filter(|t| t.name.to_lowercase().starts_with(&pre)).collect();
            assert!(!tables.is_empty(), "{name}");
            let all = Ahead::new(&*conn);
            capture::ahead(&all, kind, &tables).await;
            for t in &tables {
                let rec = capture::table_rec(&all, kind, t).await.unwrap();
                old_lookups::check_rec_always(&*conn, kind, t, &rec).await;
                n += 1;
            }
            if tx {
                conn.execute("ROLLBACK", 0).await.unwrap();
            }
        }
    }
    assert!(n > 300, "{n}");
    assert!(old_lookups::COMPARED.load(Ordering::Relaxed) - before >= n, "compared less than asked");
}

#[tokio::test(flavor = "multi_thread")]
async fn every_shape_reads_as_before_postgres() {
    own_db(DbKind::Postgres, "backup_lookups", async |env, id, db| every_shape(DbKind::Postgres, env, id, db).await).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_shape_reads_as_before_mysql() {
    own_db(DbKind::Mysql, "backup_lookups", async |env, id, db| every_shape(DbKind::Mysql, env, id, db).await).await;
}

/// A child in another database, and an account that may not read the child.
#[tokio::test(flavor = "multi_thread")]
async fn other_database_and_no_rights_read_as_before() {
    own_db(DbKind::Mysql, "backup_lookups", async |env, id, db| {
        let tab = env.tab(id).await;
        tab.ok("CREATE TABLE n1151b_p (id int PRIMARY KEY, v int)").await;
        tab.ok(&format!("CREATE TABLE {db}_2.n1151b_far (id int PRIMARY KEY, p int, FOREIGN KEY (p) REFERENCES {db}.n1151b_p (id) ON DELETE CASCADE)")).await;
        let conn = rel(env, &tab.sid).await;
        let mut refused = 0;
        for sql in ["DELETE FROM n1151b_p WHERE id = 1".to_owned(), format!("DELETE FROM {db}_2.n1151b_far WHERE id = 1"), "UPDATE n1151b_p SET v = 1 WHERE id = 1".to_owned(), format!("DROP TABLE n1151b_p, {db}_2.n1151b_far")] {
            let p = old_lookups::scope_both_ways(DbKind::Mysql, &*conn, Some(db), scope::analyze(DbKind::Mysql, &sql), false, 1 << 30, true).await.unwrap();
            refused += u32::from(p.needs_decision);
        }
        assert!(refused >= 2, "{refused}");
    })
    .await;
    own_db(DbKind::Postgres, "backup_lookups", async |env, id, db| {
        let tab = env.tab(id).await;
        let role = format!("{db}_app");
        for s in [
            "CREATE TABLE n1151b_p (id int PRIMARY KEY, v int)".to_owned(),
            "CREATE TABLE n1151b_c (id int PRIMARY KEY, p int REFERENCES n1151b_p (id) ON DELETE CASCADE)".to_owned(),
            format!("CREATE ROLE {role} NOLOGIN"),
            format!("GRANT USAGE ON SCHEMA public TO {role}"),
            format!("GRANT SELECT, DELETE, UPDATE ON n1151b_p TO {role}"),
        ] {
            tab.ok(&s).await;
        }
        let conn = rel(env, &tab.sid).await;
        conn.execute(&format!("SET ROLE {role}"), 0).await.unwrap();
        for sql in ["DELETE FROM n1151b_p WHERE id = 1", "DELETE FROM n1151b_c WHERE id = 1", "UPDATE n1151b_p SET v = 1", "DROP TABLE n1151b_c", "DELETE FROM n1151b_p"] {
            let _ = old_lookups::scope_both_ways(DbKind::Postgres, &*conn, Some(db), scope::analyze(DbKind::Postgres, sql), false, 1 << 30, true).await;
        }
        for name in ["n1151b_p", "n1151b_c"] {
            let t = Tbl { database: db.to_owned(), schema: Some("public".into()), name: name.into() };
            let rec = capture::table_rec(&*conn, DbKind::Postgres, &t).await.unwrap();
            old_lookups::check_rec_always(&*conn, DbKind::Postgres, &t, &rec).await;
        }
        conn.execute("RESET ROLE", 0).await.unwrap();
        tab.ok(&format!("DROP OWNED BY {role}")).await;
    })
    .await;
}

fn firsts(r: &[db_client_lib::error::DbResult<Vec<Vec<Option<String>>>>]) -> Vec<String> {
    r.iter()
        .map(|r| match r {
            Ok(rows) => rows.iter().map(|r| r.iter().map(|c| c.clone().unwrap_or_else(|| "∅".into())).collect::<Vec<_>>().join(",")).collect::<Vec<_>>().join("|"),
            Err(e) => format!("!{}", e.code.clone().unwrap_or_default()),
        })
        .collect()
}

/// Each statement gets its own answer (or its own error), as if sent one by one.
async fn own_answers(kind: DbKind, conn: &dyn RelationalConnection) {
    let sets: &[&[&str]] = &[
        &["SELECT 1", "SELECT 2 UNION ALL SELECT 3 ORDER BY 1", "SELECT 4 WHERE 1 = 0", "SELECT NULL, 'a;b -- c'", "SELECT 5 -- end", "SELECT 6;"],
        &["SELECT 1", "SELECT * FROM n1151b_nosuch", "SELECT 2", "SELECT * FROM n1151b_nosuch2", "SELECT 3"],
        &["SELECT * FROM n1151b_nosuch", "SELECT 1", "SELECT 2"],
        &["SELECT 1", "SELECT 2", "SELECT * FROM n1151b_nosuch"],
        &["SELECT 1", "SELEC 2", "SELECT 3"],
        &["SELEC 1"],
        &["SELECT 1"],
        &[],
    ];
    for set in sets {
        // `SELECT 4 WHERE` needs FROM DUAL on MySQL 5.7; fine on 8.
        let sqls: Vec<String> = set.iter().map(|s| (*s).to_owned()).collect();
        let many = conn.text_rows_many(&sqls).await;
        let mut single = Vec::new();
        for s in &sqls {
            single.push(conn.text_rows(s).await);
        }
        assert_eq!(firsts(&many), firsts(&single), "{kind:?} {set:?}");
        // The errors too, word for word (position, detail).
        assert_eq!(format!("{many:?}"), format!("{single:?}"), "{kind:?} {set:?}");
        assert_eq!(many.len(), sqls.len());
    }
    let many: Vec<String> = (0..250).map(|i| format!("SELECT {i}")).collect();
    assert_eq!(firsts(&conn.text_rows_many(&many).await), (0..250).map(|i| i.to_string()).collect::<Vec<_>>());
    let set = if kind == DbKind::Mysql { "SET SESSION information_schema_stats_expiry = 0" } else { "SET LOCAL lock_timeout = '2s'" };
    assert_eq!(firsts(&conn.text_rows_many(&["SELECT 1".into(), set.into(), "SELECT 2".into()]).await), ["1", "", "2"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn each_statement_gets_its_own_answer() {
    let env = Env::new();
    let pool = std::env::var("TEST_PGBOUNCER_URL").ok().filter(|u| !u.is_empty()).and_then(|u| pg_from(&u)).map(|(mut c, p)| {
        c.transaction_pool = Some(true);
        (c, p)
    });
    // A pooler the app doesn't know is one.
    let unknown = pool.clone().map(|(mut c, p)| {
        c.transaction_pool = Some(false);
        (c, p)
    });
    for (kind, src) in [(DbKind::Postgres, pg_from_env()), (DbKind::Postgres, pool), (DbKind::Postgres, unknown), (DbKind::Mysql, mysql_from_env())] {
        let Some((cfg, pw)) = src else {
            skipped("each_statement_gets_its_own_answer", &format!("a {kind:?} server is missing"));
            continue;
        };
        let id = env.add(cfg, pw).await;
        let tab = env.tab(&id).await;
        let conn = rel(&env, &tab.sid).await;
        own_answers(kind, &*conn).await;
        // Inside a transaction: an error leaves the ones after it as if sent one by one (on
        // PostgreSQL refused, on MySQL answered), and the transaction is known to have failed.
        conn.execute("BEGIN", 0).await.unwrap();
        let r = conn.text_rows_many(&["SELECT 1".into(), "SELECT * FROM n1151b_nosuch".into(), "SELECT 2".into()]).await;
        let want: &[&str] = if kind == DbKind::Postgres { &["1", "!42P01", "!25P02"] } else { &["1", "!1146 (42S02)", "2"] };
        assert_eq!(firsts(&r), want);
        assert_eq!(conn.tx_status(), if kind == DbKind::Postgres { TxStatus::Failed } else { TxStatus::Active });
        conn.execute("ROLLBACK", 0).await.unwrap();
        assert_eq!(firsts(&conn.text_rows_many(&["SELECT 7".into()]).await), ["7"]);
    }
}

/// Stop in the middle of a batch ends it there: the statement isn't sent again.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_batch_stops_it() {
    let env = Env::new();
    let pool = std::env::var("TEST_PGBOUNCER_URL").ok().filter(|u| !u.is_empty()).and_then(|u| pg_from(&u)).map(|(mut c, p)| {
        c.transaction_pool = Some(true);
        (c, p)
    });
    for (kind, src, sleep, code) in [(DbKind::Postgres, pg_from_env(), "SELECT pg_sleep(20)", "57014"), (DbKind::Postgres, pool, "SELECT pg_sleep(20)", "57014"), (DbKind::Mysql, mysql_from_env(), "SELECT /*+ MAX_EXECUTION_TIME(20000) */ count(*) FROM information_schema.COLUMNS a, information_schema.COLUMNS b, information_schema.COLUMNS c", "1317")] {
        let Some((cfg, pw)) = src else {
            skipped("stopping_a_batch_stops_it", &format!("no {kind:?} server"));
            continue;
        };
        let id = env.add(cfg, pw).await;
        for tx in [false, true] {
            let tab = env.tab(&id).await;
            let conn = rel(&env, &tab.sid).await;
            if tx {
                conn.execute("BEGIN", 0).await.unwrap();
            }
            let started = std::time::Instant::now();
            let sqls = ["SELECT 1".to_owned(), sleep.to_owned()];
            let (r, _) = tokio::join!(conn.text_rows_many(&sqls), async {
                tokio::time::sleep(std::time::Duration::from_millis(700)).await;
                conn.cancel().await.unwrap()
            });
            assert!(started.elapsed().as_secs() < 8, "{kind:?} went on after Stop");
            let r = firsts(&r);
            assert_eq!(r[0], "1", "{kind:?}");
            assert!(r[1].starts_with(&format!("!{code}")), "{kind:?} {r:?}");
            // No transaction of ours stays behind.
            if !tx {
                assert_eq!(conn.tx_status(), TxStatus::Idle, "{kind:?}");
                assert_eq!(firsts(&conn.text_rows_many(&["SELECT 7".into(), "SELECT 8".into()]).await), ["7", "8"]);
            }
        }
    }
}

/// What was asked ahead is forgotten as soon as anything else runs: a later look sees what
/// changed since.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_asked_ahead_outlives_another_statement() {
    for kind in [DbKind::Postgres, DbKind::Mysql] {
        own_db(kind, "backup_lookups", async |env, id, db| {
            let (tab, other) = (env.tab(id).await, env.tab(id).await);
            for s in ["CREATE TABLE n1151b_p (id int PRIMARY KEY, v int)", "INSERT INTO n1151b_p VALUES (1, 1)"] {
                tab.ok(s).await;
            }
            let conn = rel(env, &tab.sid).await;
            let t = Tbl { database: db.to_owned(), schema: (kind == DbKind::Postgres).then(|| "public".to_owned()), name: "n1151b_p".into() };
            let a = Ahead::new(&*conn);
            capture::ahead(&a, kind, std::slice::from_ref(&t)).await;
            assert_eq!(capture::table_rec(&a, kind, &t).await.unwrap().columns.len(), 2);
            other.ok("ALTER TABLE n1151b_p ADD COLUMN w int").await;
            a.execute("SELECT 1", 1).await.unwrap();
            assert_eq!(capture::table_rec(&a, kind, &t).await.unwrap().columns.len(), 3);
            other.ok("ALTER TABLE n1151b_p ADD COLUMN x int").await;
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            let (r, ()) = tokio::join!(a.stream_rows("SELECT id FROM n1151b_p", tx), async { while rx.recv().await.is_some() {} });
            r.unwrap();
            assert_eq!(capture::table_rec(&a, kind, &t).await.unwrap().columns.len(), 4);
        })
        .await;
    }
}

/// MySQL shows the default of a TIMESTAMP in the session's time zone. A backup is read in UTC:
/// its definition too, also when the session is somewhere else and was asked ahead.
#[tokio::test(flavor = "multi_thread")]
async fn definitions_are_read_in_utc() {
    use db_client_lib::edit::{CellValue, Change, EditValue, SetValue};
    own_db(DbKind::Mysql, "backup_lookups", async |env, id, db| {
        let tab = env.tab(id).await;
        for s in ["CREATE TABLE n1151b_z (id int PRIMARY KEY, v int, t timestamp NOT NULL DEFAULT '2020-01-01 00:00:00')", "INSERT INTO n1151b_z (id, v) VALUES (1, 1)"] {
            tab.ok("SET time_zone = '+00:00'").await;
            tab.ok(s).await;
        }
        let mut ddl = Vec::new();
        for (v, zone) in [("2", "+00:00"), ("3", "+05:30")] {
            rel(env, &tab.sid).await.execute(&format!("SET time_zone = '{zone}'"), 0).await.unwrap();
            let t = db_client_lib::drivers::TableRef { database: db.to_owned(), schema: None, name: "n1151b_z".into() };
            let change = Change::Update {
                key: vec![CellValue { column: "id".into(), value: db_client_lib::value::Cell::Text("1".into()) }],
                old: vec![],
                set: vec![SetValue { column: "v".into(), value: EditValue::Text(v.into()) }],
            };
            db_client_lib::commands::edit::save_with(&env.state, &tab.sid, &t, &[change], false, None, db_client_lib::backup::before::Choice::Auto).await.unwrap();
            let e = env.last(id);
            ddl.push(env.read_all(&e).into_iter().find_map(|r| match r {
                db_client_lib::backup::format::Rec::Table(t) => Some(t.ddl.clone()),
                _ => None,
            }));
        }
        assert!(ddl[0].as_ref().unwrap().contains("DEFAULT '2020-01-01 00:00:00'"), "{ddl:?}");
        assert_eq!(ddl[0], ddl[1]);
    })
    .await;
}

/// A NUL in the WHERE: PostgreSQL's protocol can't carry it. As in 1.15.0 the plan goes on and the
/// change fails as a backup that didn't work, never as a lost connection.
#[tokio::test(flavor = "multi_thread")]
async fn a_nul_character_is_not_a_lost_connection() {
    for kind in [DbKind::Postgres, DbKind::Mysql] {
        own_db(kind, "a_nul_character_is_not_a_lost_connection", async |env, id, _| {
            let tab = env.tab(id).await;
            for s in ["CREATE TABLE n1151b_n (id int PRIMARY KEY, v varchar(9))", "INSERT INTO n1151b_n VALUES (1, 'a')"] {
                tab.ok(s).await;
            }
            let sql = "UPDATE n1151b_n SET v = 'b' WHERE v = 'a\0'";
            let plan = db_client_lib::commands::backup::backup_plan_in(&env.state, &tab.sid, None, &[sql.to_owned()], false).await;
            assert!(plan.is_ok(), "{kind:?} {plan:?}");
            let r = tab.run_backup(sql, before::Choice::Auto).await.map(|_| ());
            if kind == DbKind::Postgres {
                assert_eq!(r.unwrap_err().code.as_deref(), Some("BACKUP_FAILED"));
                assert_eq!(tab.rows("SELECT v FROM n1151b_n").await, [["a"]]);
            } else {
                // MySQL takes it, and its default collation skips the character: 'a' matches.
                r.unwrap();
                assert_eq!(tab.rows("SELECT v FROM n1151b_n").await, [["b"]]);
            }
        })
        .await;
    }
}
