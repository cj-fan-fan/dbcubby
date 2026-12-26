//! PostgreSQL statements that drop tables, columns or rows they don't name, and the backup made
//! before them:
//!
//! - `DROP SCHEMA a, b CASCADE`: every schema named, not only the first.
//! - A schema holding partitions of a table elsewhere: the partitions go with it, rows and all.
//! - `DROP SCHEMA x CASCADE` where tables elsewhere use what x holds: an enum, a domain, a
//!   composite type, an extension's type as a column type; a function a generated column
//!   computes with. Those columns go too, so those tables are backed up with their rows; a
//!   table that only loses a default or a constraint keeps its rows and is backed up as
//!   structure only.
//! - `DROP EXTENSION e`, with or without CASCADE: the extension's own tables (pg_cron's
//!   `cron.job`) go with it.
//! - `DROP ACCESS METHOD a CASCADE`: the tables using it go.
//! - `DROP TABLE r CASCADE`: a column elsewhere of r's row type (or of a view on r) goes.
//!
//! Unchanged: a schema not there or empty asks and backs up nothing; one whose tables nothing
//! else uses backs up its own tables, as before; an extension with no tables of its own, or
//! not installed, backs up nothing and asks nothing. Each is run in a query tab and in "Run
//! SQL File". Needs `TEST_PG_URL` (an account that may create databases and trusted
//! extensions); the access method, `TEST_PG_SCRATCH_URL` (a superuser).

mod backup_common;

use std::sync::Arc;

use backup_common::*;
use db_client_lib::backup::before::{Choice, Mode};
use db_client_lib::backup::format::Rec;
use db_client_lib::backup::model::Entry;
use db_client_lib::backup::restore::Request;
use db_client_lib::commands::backup::FileHook;
use db_client_lib::drivers::{AnyConnection, DbKind};
use db_client_lib::error::DbResult;
use db_client_lib::store::config::ConnectionConfig;
use db_client_lib::transfer::job::{Decision, Job, Question, Sink, Summary};
use db_client_lib::transfer::sqlfile::{self, SqlFileRequest};

struct Asked(std::sync::Mutex<Vec<(Option<String>, serde_json::Value)>>, Decision);

impl Sink for Asked {
    fn progress(&self, _: &db_client_lib::transfer::job::Progress) {}
    fn ask(&self, q: Question, answer: tokio::sync::oneshot::Sender<Decision>) {
        let data = q.error.data.as_deref().cloned().unwrap_or_default();
        self.0.lock().unwrap().push((q.error.code.clone(), data));
        let _ = answer.send(self.1);
    }
}

/// "Run SQL File" as the app runs it, giving `answer` when asked.
async fn load_answering(env: &Env, id: &str, db: &str, text: &str, answer: Decision) -> (DbResult<Summary>, Vec<(Option<String>, serde_json::Value)>) {
    let file = env.dir.join(format!("{}.sql", short()));
    std::fs::write(&file, text).unwrap();
    let rel = match env.state.open_dedicated(id, Some(db)).await.unwrap() {
        AnyConnection::Relational(c) => c,
        _ => panic!("not relational"),
    };
    let asked = Arc::new(Asked(Default::default(), answer));
    let job = Job::new("drop", asked.clone());
    let hook = FileHook::new(&env.state, env.state.saved(id).await.unwrap(), rel.clone(), Some(db.to_owned()), Choice::Auto, "drop.sql".into(), Some(job.clone()), true, false);
    let req = SqlFileRequest { path: file.display().to_string(), encoding: None, skip_errors: false, ask_encoding: false };
    let r = sqlfile::run_hooked(rel.clone(), DbKind::Postgres, &req, &job, Some(&hook)).await;
    drop(hook);
    let _ = rel.close().await;
    let asked = asked.0.lock().unwrap().clone();
    (r, asked)
}

/// The tables of a plan: `schema.name`, with `(structure only)` after those backed up so.
async fn planned(env: &Env, t: &Tab<'_>, sql: &str) -> (Mode, Vec<String>) {
    let p = env.plan(t, &[sql.to_owned()]).await;
    let mut tables: Vec<String> = p[0]
        .tables
        .iter()
        .map(|x| format!("{}.{}{}", x.schema.as_deref().unwrap_or("?"), x.name, if x.structure_only { " (structure only)" } else { "" }))
        .collect();
    tables.sort();
    (p[0].mode, tables)
}

/// What a backup holds: each table as `schema.name`, then its rows as written.
fn held(env: &Env, e: &Entry) -> Vec<(String, bool, String)> {
    let mut out: Vec<(String, bool, String)> = Vec::new();
    for r in env.read_all(e) {
        match r {
            Rec::Table(t) => out.push((format!("{}.{}", t.schema.as_deref().unwrap_or("?"), t.name), t.structure_only, String::new())),
            Rec::Rows(rows) => {
                if let Some(last) = out.last_mut() {
                    last.2.push_str(&format!("{rows:?}"));
                }
            }
            _ => {}
        }
    }
    out.sort();
    out
}

fn held_names(env: &Env, e: &Entry) -> Vec<String> {
    held(env, e).into_iter().map(|(n, so, _)| if so { format!("{n} (structure only)") } else { n }).collect()
}

/// The rows a backup holds for `table`, as written.
fn rows_of(env: &Env, e: &Entry, table: &str) -> String {
    held(env, e).into_iter().find(|(n, _, _)| n == table).map(|(_, _, r)| r).unwrap_or_else(|| panic!("{table} not in the backup"))
}

/// Three schemas with one table each, `"B c"` among them.
async fn three_schemas(t: &Tab<'_>) {
    for sql in [
        "DROP SCHEMA IF EXISTS a, b, \"B c\" CASCADE",
        "CREATE SCHEMA a",
        "CREATE SCHEMA b",
        "CREATE SCHEMA \"B c\"",
        "CREATE TABLE a.ta (id int PRIMARY KEY, v text)",
        "CREATE TABLE b.tb (id int PRIMARY KEY, v text)",
        "CREATE TABLE \"B c\".tc (id int PRIMARY KEY, v text)",
        "INSERT INTO a.ta VALUES (1, 'in-a')",
        "INSERT INTO b.tb VALUES (1, 'in-b')",
        "INSERT INTO \"B c\".tc VALUES (1, 'in-bc')",
    ] {
        t.ok(sql).await;
    }
}

#[tokio::test]
async fn several_schemas_dropped_at_once_are_each_backed_up() {
    own_db(DbKind::Postgres, "several_schemas_dropped_at_once_are_each_backed_up", async |env, id, db| {
        let t = env.tab(id).await;
        three_schemas(&t).await;
        assert_eq!(planned(env, &t, "DROP SCHEMA a, b CASCADE").await, (Mode::Tables, vec!["a.ta".to_owned(), "b.tb".to_owned()]));
        let sql = "DROP SCHEMA IF EXISTS a, \"B c\", never_there CASCADE";
        assert_eq!(planned(env, &t, sql).await, (Mode::Tables, vec!["B c.tc".to_owned(), "a.ta".to_owned()]));
        // Run in a query tab: every table of every schema is in the backup, rows and all.
        let before = env.list(id).len();
        t.run_backup(sql, Choice::Auto).await.unwrap();
        assert_eq!(env.list(id).len(), before + 1);
        let e = env.last(id);
        assert_eq!(held_names(env, &e), ["B c.tc", "a.ta"]);
        assert!(rows_of(env, &e, "a.ta").contains("in-a") && rows_of(env, &e, "B c.tc").contains("in-bc"));
        // In a SQL file: the same, without a question.
        three_schemas(&t).await;
        let (r, asked) = load_answering(env, id, db, "DROP SCHEMA a, b, \"B c\" CASCADE;\n", Decision::Abort).await;
        r.unwrap();
        assert!(asked.is_empty(), "{asked:?}");
        let e = env.last(id);
        assert_eq!(held_names(env, &e), ["B c.tc", "a.ta", "b.tb"]);
        assert!(rows_of(env, &e, "b.tb").contains("in-b"));
    })
    .await;
}

/// `parts` holds a partition of `public.ev`; `x` holds an enum, a domain, a composite type,
/// the citext extension, a function a generated column uses, a sequence a default uses, and
/// a table another table's foreign key points at. `public.u` uses all of them; `public.holder`
/// has a column of u's row type, and `public.wrapped` one of a composite type holding the enum.
async fn schema_users(t: &Tab<'_>) {
    for sql in [
        "DROP TABLE IF EXISTS public.ev, public.holder, public.u, public.only_default, public.fk_only, public.untouched, public.wrapped CASCADE",
        "DROP TYPE IF EXISTS public.wrap",
        "DROP SCHEMA IF EXISTS parts, x CASCADE",
        "CREATE SCHEMA parts",
        "CREATE SCHEMA x",
        "CREATE TABLE public.ev (id int, at date) PARTITION BY RANGE (at)",
        "CREATE TABLE public.ev24 PARTITION OF public.ev FOR VALUES FROM ('2024-01-01') TO ('2025-01-01')",
        "CREATE TABLE parts.ev25 PARTITION OF public.ev FOR VALUES FROM ('2025-01-01') TO ('2026-01-01')",
        "INSERT INTO public.ev VALUES (1, '2024-05-05'), (2, '2025-05-05')",
        "CREATE TYPE x.mood AS ENUM ('calm', 'cross')",
        "CREATE DOMAIN x.pos AS int CHECK (VALUE > 0)",
        "CREATE TYPE x.pair AS (a int, b int)",
        "CREATE EXTENSION citext SCHEMA x",
        "CREATE FUNCTION x.twice(i int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT i * 2'",
        "CREATE SEQUENCE x.s",
        "CREATE TABLE x.own (id int PRIMARY KEY, v text)",
        "INSERT INTO x.own VALUES (7, 'own-row')",
        "CREATE TABLE public.u (id int PRIMARY KEY, m x.mood, p x.pos, pr x.pair, e x.citext, g int GENERATED ALWAYS AS (x.twice(id)) STORED, keep text)",
        "INSERT INTO public.u (id, m, p, pr, e, keep) VALUES (1, 'cross', 3, ROW(4, 5), 'MixedCase', 'kept')",
        "CREATE TABLE public.holder (id int PRIMARY KEY, whole public.u)",
        "INSERT INTO public.holder SELECT 1, u FROM public.u u",
        "CREATE TYPE public.wrap AS (m x.mood, note text)",
        "CREATE TABLE public.wrapped (id int PRIMARY KEY, w public.wrap)",
        "INSERT INTO public.wrapped VALUES (1, ROW('calm', 'wrapped-note'))",
        "CREATE TABLE public.only_default (id int PRIMARY KEY, n bigint DEFAULT nextval('x.s'), v text)",
        "INSERT INTO public.only_default (id, v) VALUES (1, 'default-row')",
        "CREATE TABLE public.fk_only (id int PRIMARY KEY, own_id int REFERENCES x.own (id))",
        "INSERT INTO public.fk_only VALUES (1, 7)",
        "CREATE TABLE public.untouched (id int PRIMARY KEY)",
    ] {
        t.ok(sql).await;
    }
}

#[tokio::test]
async fn a_schema_takes_partitions_and_columns_from_other_schemas() {
    own_db(DbKind::Postgres, "a_schema_takes_partitions_and_columns_from_other_schemas", async |env, id, db| {
        let t = env.tab(id).await;
        schema_users(&t).await;
        // The partition in its own schema: backed up like DROP TABLE parts.ev25.
        assert_eq!(planned(env, &t, "DROP SCHEMA parts CASCADE").await, (Mode::Tables, vec!["parts.ev25".to_owned()]));
        // Without CASCADE: x isn't empty, so the server refuses; nothing beyond x is planned.
        assert_eq!(planned(env, &t, "DROP SCHEMA x").await.1, ["x.own"]);
        // With CASCADE: the columns of x's types and the generated column go, so u is backed
        // up with its rows, and so are holder and wrapped, whose values lose those fields; a
        // table losing only a default or a foreign key, structure only.
        let sql = "DROP SCHEMA x CASCADE";
        assert_eq!(
            planned(env, &t, sql).await,
            (
                Mode::Tables,
                vec![
                    "public.fk_only (structure only)".to_owned(),
                    "public.holder".to_owned(),
                    "public.only_default (structure only)".to_owned(),
                    "public.u".to_owned(),
                    "public.wrapped".to_owned(),
                    "x.own".to_owned(),
                ]
            )
        );
        t.run_backup("DROP SCHEMA parts CASCADE", Choice::Auto).await.unwrap();
        let e = env.last(id);
        assert_eq!(held_names(env, &e), ["parts.ev25"]);
        assert!(rows_of(env, &e, "parts.ev25").contains("2025-05-05"), "{:?}", held(env, &e));
        assert_eq!(t.rows("SELECT count(*) FROM public.ev").await, [["1"]], "the partition's row went with it");
        t.run_backup(sql, Choice::Auto).await.unwrap();
        let e = env.last(id);
        assert_eq!(held_names(env, &e), ["public.fk_only (structure only)", "public.holder", "public.only_default (structure only)", "public.u", "public.wrapped", "x.own"]);
        let u = rows_of(env, &e, "public.u");
        for v in ["cross", "MixedCase", "kept"] {
            assert!(u.contains(v), "{v}: {u}");
        }
        assert!(rows_of(env, &e, "public.holder").contains("MixedCase"), "{:?}", held(env, &e));
        assert!(rows_of(env, &e, "public.wrapped").contains("calm"), "{:?}", held(env, &e));
        assert_eq!(t.rows("SELECT w::text FROM public.wrapped").await, [["(wrapped-note)"]], "the field went");
        assert!(rows_of(env, &e, "x.own").contains("own-row"));
        // The columns really went: only id and keep are left.
        assert_eq!(
            t.rows("SELECT string_agg(attname, ',' ORDER BY attnum) FROM pg_attribute WHERE attrelid = 'public.u'::regclass AND attnum > 0 AND NOT attisdropped").await,
            [["id,keep"]]
        );
        // In a SQL file: the same, without a question (one backup for the file's statements).
        schema_users(&t).await;
        let before = env.list(id).len();
        let (r, asked) = load_answering(env, id, db, "DROP SCHEMA parts CASCADE;\nDROP SCHEMA x CASCADE;\n", Decision::Abort).await;
        r.unwrap();
        assert!(asked.is_empty(), "{asked:?}");
        assert_eq!(env.list(id).len(), before + 1);
        let e = env.last(id);
        assert_eq!(
            held_names(env, &e),
            ["parts.ev25", "public.fk_only (structure only)", "public.holder", "public.only_default (structure only)", "public.u", "public.wrapped", "x.own"]
        );
        assert!(rows_of(env, &e, "public.u").contains("MixedCase") && rows_of(env, &e, "parts.ev25").contains("2025-05-05"));
        t.ok("DROP TABLE public.ev, public.holder, public.u, public.only_default, public.fk_only, public.untouched, public.wrapped").await;
    })
    .await;
}

/// What stays as it was: a schema not there, an empty one, and one whose tables nothing else
/// uses (its own tables only, no question).
#[tokio::test]
async fn schemas_nothing_else_uses_are_as_before() {
    own_db(DbKind::Postgres, "schemas_nothing_else_uses_are_as_before", async |env, id, db| {
        let t = env.tab(id).await;
        for sql in [
            "CREATE SCHEMA empty_one",
            "CREATE SCHEMA alone",
            "CREATE TYPE alone.kind AS ENUM ('x')",
            "CREATE TABLE alone.t1 (id int PRIMARY KEY, k alone.kind)",
            "CREATE TABLE public.elsewhere (id int PRIMARY KEY)",
            // A foreign key from the schema to a table elsewhere: that table only loses the
            // checks the server keeps for the key, nothing of its own.
            "CREATE TABLE alone.t2 (id int PRIMARY KEY, t1 int REFERENCES alone.t1 (id), e int REFERENCES public.elsewhere (id))",
            "INSERT INTO alone.t1 VALUES (1, 'x')",
        ] {
            t.ok(sql).await;
        }
        for sql in ["DROP SCHEMA IF EXISTS never_there CASCADE", "DROP SCHEMA empty_one CASCADE", "DROP SCHEMA IF EXISTS never_there, empty_two"] {
            assert_eq!(planned(env, &t, sql).await, (Mode::None, vec![]), "{sql}");
        }
        let before = env.list(id).len();
        t.run_backup("DROP SCHEMA empty_one CASCADE", Choice::Auto).await.unwrap();
        assert_eq!(env.list(id).len(), before, "nothing to back up");
        assert_eq!(planned(env, &t, "DROP SCHEMA alone CASCADE").await, (Mode::Tables, vec!["alone.t1".to_owned(), "alone.t2".to_owned()]));
        let (r, asked) = load_answering(env, id, db, "DROP SCHEMA alone CASCADE;\n", Decision::Abort).await;
        r.unwrap();
        assert!(asked.is_empty(), "{asked:?}");
        assert_eq!(held_names(env, &env.last(id)), ["alone.t1", "alone.t2"]);
        t.ok("DROP TABLE public.elsewhere").await;
    })
    .await;
}

/// A database of its own on a server where the account is a superuser (`TEST_PG_SCRATCH_URL`;
/// making an access method needs one), dropped when `body` is over, also when it fails.
async fn scratch_db(name: &str, body: impl std::ops::AsyncFnOnce(&Env, &str, &str)) {
    use futures_util::FutureExt;
    let Some(url) = std::env::var("TEST_PG_SCRATCH_URL").ok().filter(|u| !u.is_empty()) else {
        return skipped(name, "TEST_PG_SCRATCH_URL not set");
    };
    let env = Env::new();
    let (cfg, pw) = pg_from(&url).unwrap();
    let admin = env.add(cfg.clone(), pw.clone()).await;
    let db = format!("v2ds_{}", short());
    let id = env.add(ConnectionConfig { id: String::new(), database: Some(db.clone()), ..cfg }, pw).await;
    env.tab(&admin).await.ok(&format!("CREATE DATABASE {db}")).await;
    let r = std::panic::AssertUnwindSafe(body(&env, &id, &db)).catch_unwind().await;
    env.tab(&admin).await.ok(&format!("DROP DATABASE {db} WITH (FORCE)")).await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

/// hstore with a table of its own (`ALTER EXTENSION … ADD TABLE`, as pg_cron has `cron.job`).
async fn hstore_with_a_table(t: &Tab<'_>) {
    for sql in [
        "DROP EXTENSION IF EXISTS hstore CASCADE",
        "DROP TABLE IF EXISTS public.ext_owned, public.uses_hstore",
        "CREATE EXTENSION hstore",
        "CREATE TABLE public.ext_owned (id int PRIMARY KEY, v text)",
        "INSERT INTO public.ext_owned VALUES (1, 'member-row'), (2, NULL)",
        "ALTER EXTENSION hstore ADD TABLE public.ext_owned",
    ] {
        t.ok(sql).await;
    }
}

const EXT_OWNED: &str = "SELECT string_agg(id || ':' || coalesce(v, 'null'), ',' ORDER BY id) FROM public.ext_owned";

#[tokio::test]
async fn an_extension_takes_its_own_tables() {
    own_db(DbKind::Postgres, "an_extension_takes_its_own_tables", async |env, id, db| {
        let t = env.tab(id).await;
        hstore_with_a_table(&t).await;
        // Without CASCADE the server drops the extension's own table too.
        for sql in ["DROP EXTENSION hstore", "drop extension if exists never_installed, hstore restrict"] {
            assert_eq!(planned(env, &t, sql).await, (Mode::Tables, vec!["public.ext_owned".to_owned()]), "{sql}");
        }
        let before = env.list(id).len();
        t.run_backup("DROP EXTENSION hstore", Choice::Auto).await.unwrap();
        assert_eq!(env.list(id).len(), before + 1);
        assert_eq!(t.rows("SELECT to_regclass('public.ext_owned') IS NULL").await, [["t"]], "the table went with it");
        let e = env.last(id);
        assert_eq!(held_names(env, &e), ["public.ext_owned"]);
        assert!(rows_of(env, &e, "public.ext_owned").contains("member-row"));
        // Restored (the query tab's undo restores the same way): the table and its rows come
        // back, no longer the extension's (the extension is gone).
        env.restore(&env.request(id, &e)).await;
        assert_eq!(t.rows(EXT_OWNED).await, [["1:member-row,2:null"]]);

        // In a SQL file: the same, without a question.
        hstore_with_a_table(&t).await;
        let (r, asked) = load_answering(env, id, db, "DROP EXTENSION hstore;\n", Decision::Abort).await;
        r.unwrap();
        assert!(asked.is_empty(), "{asked:?}");
        let e = env.last(id);
        assert_eq!(held_names(env, &e), ["public.ext_owned"]);
        t.ok("DROP TABLE IF EXISTS public.ext_owned").await;
        env.restore(&env.request(id, &e)).await;
        assert_eq!(t.rows(EXT_OWNED).await, [["1:member-row,2:null"]], "restored from the backups page");

        // With CASCADE: its own table and the tables with a column of its type.
        hstore_with_a_table(&t).await;
        t.ok("CREATE TABLE public.uses_hstore (id int PRIMARY KEY, h hstore, keep text)").await;
        assert_eq!(
            planned(env, &t, "DROP EXTENSION hstore CASCADE").await,
            (Mode::Tables, vec!["public.ext_owned".to_owned(), "public.uses_hstore".to_owned()])
        );
        t.ok("DROP TABLE public.uses_hstore").await;
        t.ok("DROP EXTENSION hstore").await;
    })
    .await;
}

/// An extension with no tables of its own, one not installed, an access method not there:
/// nothing backed up, nothing asked (an extension not installed used to ask with CASCADE).
#[tokio::test]
async fn extensions_without_tables_or_not_installed_are_as_before() {
    own_db(DbKind::Postgres, "extensions_without_tables_or_not_installed_are_as_before", async |env, id, db| {
        let t = env.tab(id).await;
        t.ok("CREATE EXTENSION citext").await;
        for sql in [
            "DROP EXTENSION citext",
            "DROP EXTENSION citext CASCADE",
            "DROP EXTENSION IF EXISTS never_installed",
            "DROP EXTENSION IF EXISTS never_installed CASCADE",
            "DROP EXTENSION never_installed CASCADE",
            "DROP EXTENSION IF EXISTS never_installed, citext CASCADE",
            "DROP ACCESS METHOD IF EXISTS never_there CASCADE",
        ] {
            assert_eq!(planned(env, &t, sql).await, (Mode::None, vec![]), "{sql}");
        }
        let before = env.list(id).len();
        t.run_backup("DROP EXTENSION IF EXISTS never_installed CASCADE", Choice::Auto).await.unwrap();
        t.run_backup("DROP EXTENSION citext", Choice::Auto).await.unwrap();
        assert_eq!(env.list(id).len(), before, "nothing to back up");
        t.ok("CREATE EXTENSION citext").await;
        let (r, asked) = load_answering(env, id, db, "DROP EXTENSION IF EXISTS never_installed CASCADE;\nDROP EXTENSION citext CASCADE;\n", Decision::Abort).await;
        r.unwrap();
        assert!(asked.is_empty(), "{asked:?}");
        assert_eq!(env.list(id).len(), before, "nothing to back up");
    })
    .await;
}

#[tokio::test]
async fn an_access_method_takes_the_tables_using_it() {
    scratch_db("an_access_method_takes_the_tables_using_it", async |env, id, db| {
        let t = env.tab(id).await;
        let setup = [
            "DROP TABLE IF EXISTS public.am_t, public.am_part, public.plain",
            "DROP ACCESS METHOD IF EXISTS heap2",
            "CREATE ACCESS METHOD heap2 TYPE TABLE HANDLER heap_tableam_handler",
            "CREATE TABLE public.am_t (id int PRIMARY KEY, v text) USING heap2",
            "INSERT INTO public.am_t VALUES (1, 'am-row')",
            "CREATE TABLE public.am_part (id int, at int) PARTITION BY RANGE (at)",
            "CREATE TABLE public.am_p1 PARTITION OF public.am_part FOR VALUES FROM (0) TO (10) USING heap2",
            "CREATE TABLE public.am_p2 PARTITION OF public.am_part FOR VALUES FROM (10) TO (20)",
            "INSERT INTO public.am_part VALUES (1, 5), (2, 15)",
            "CREATE TABLE public.plain (id int PRIMARY KEY)",
        ];
        for sql in setup {
            t.ok(sql).await;
        }
        let sql = "DROP ACCESS METHOD heap2 CASCADE";
        assert_eq!(planned(env, &t, sql).await, (Mode::Tables, vec!["public.am_p1".to_owned(), "public.am_t".to_owned()]));
        // Without CASCADE the server refuses while tables use it.
        assert_eq!(planned(env, &t, "DROP ACCESS METHOD heap2").await, (Mode::None, vec![]));
        t.run_backup(sql, Choice::Auto).await.unwrap();
        let e = env.last(id);
        assert_eq!(held_names(env, &e), ["public.am_p1", "public.am_t"]);
        assert!(rows_of(env, &e, "public.am_t").contains("am-row"));
        assert_eq!(t.rows("SELECT count(*) FROM public.am_part").await, [["1"]], "the partition went");
        // In a SQL file: the same, without a question.
        for sql in setup {
            t.ok(sql).await;
        }
        let (r, asked) = load_answering(env, id, db, &format!("{sql};\n"), Decision::Abort).await;
        r.unwrap();
        assert!(asked.is_empty(), "{asked:?}");
        assert_eq!(held_names(env, &env.last(id)), ["public.am_p1", "public.am_t"]);
    })
    .await;
}

/// `r`, a table with columns of r's row type (and an array of it), a view on r and a table with
/// a column of the view's row type, a table with a foreign key to r.
async fn row_type_users(t: &Tab<'_>) {
    for sql in [
        "DROP TABLE IF EXISTS public.holder, public.vholder, public.fk_r, public.r CASCADE",
        "CREATE TABLE public.r (id int PRIMARY KEY, v text)",
        "INSERT INTO public.r VALUES (1, 'in-r')",
        "CREATE TABLE public.holder (id int PRIMARY KEY, whole public.r, many public.r[], keep text)",
        "INSERT INTO public.holder VALUES (1, ROW(1, 'held'), ARRAY[ROW(2, 'in-array')::public.r], 'kept')",
        "CREATE VIEW public.rv AS SELECT id, v FROM public.r",
        "CREATE TABLE public.vholder (id int PRIMARY KEY, w public.rv)",
        "INSERT INTO public.vholder VALUES (1, ROW(3, 'through-view'))",
        "CREATE TABLE public.fk_r (id int PRIMARY KEY, r_id int REFERENCES public.r (id))",
        "INSERT INTO public.fk_r VALUES (1, 1)",
    ] {
        t.ok(sql).await;
    }
}

#[tokio::test]
async fn a_table_dropped_with_cascade_takes_columns_of_its_row_type() {
    own_db(DbKind::Postgres, "a_table_dropped_with_cascade_takes_columns_of_its_row_type", async |env, id, db| {
        let t = env.tab(id).await;
        row_type_users(&t).await;
        let all = || vec!["public.fk_r".to_owned(), "public.holder".to_owned(), "public.r".to_owned(), "public.vholder".to_owned()];
        let sql = "DROP TABLE public.r CASCADE";
        assert_eq!(planned(env, &t, sql).await, (Mode::Tables, all()));
        // Without CASCADE the server refuses while anything uses r: r alone, as before.
        assert_eq!(planned(env, &t, "DROP TABLE public.r").await, (Mode::Tables, vec!["public.r".to_owned()]));
        t.run_backup(sql, Choice::Auto).await.unwrap();
        let e = env.last(id);
        assert_eq!(held_names(env, &e), all());
        let h = rows_of(env, &e, "public.holder");
        for v in ["held", "in-array", "kept"] {
            assert!(h.contains(v), "{v}: {h}");
        }
        assert!(rows_of(env, &e, "public.vholder").contains("through-view"), "{:?}", held(env, &e));
        let cols = |table: &'static str| {
            let t = &t;
            async move {
                t.rows(&format!("SELECT string_agg(attname, ',' ORDER BY attnum) FROM pg_attribute WHERE attrelid = 'public.{table}'::regclass AND attnum > 0 AND NOT attisdropped")).await
            }
        };
        assert_eq!(cols("holder").await, [["id,keep"]], "the columns of r's type went");
        assert_eq!(cols("vholder").await, [["id"]], "the column of the view's type went");
        // Restored: r, the table with columns of its type and the one with the foreign key
        // (r is made first and its view rebuilt), then the table with a column of the view's
        // type (the view is rebuilt at the end of a restore, after the other tables' columns).
        let req = |tables: &[&str]| Request { tables: tables.iter().map(|t| t.to_string()).collect(), ..env.request(id, &e) };
        env.restore(&req(&["public.r", "public.holder", "public.fk_r"])).await;
        assert_eq!(
            t.rows("SELECT row_to_json(h)::text FROM public.holder h").await,
            [[r#"{"id":1,"keep":"kept","whole":{"id":1,"v":"held"},"many":[{"id":2,"v":"in-array"}]}"#]]
        );
        assert_eq!(t.rows("SELECT v FROM public.r").await, [["in-r"]]);
        env.restore(&req(&["public.vholder"])).await;
        assert_eq!(t.rows("SELECT w::text FROM public.vholder").await, [["(3,through-view)"]]);

        // In a SQL file: the same, without a question.
        row_type_users(&t).await;
        let (r, asked) = load_answering(env, id, db, &format!("{sql};\n"), Decision::Abort).await;
        r.unwrap();
        assert!(asked.is_empty(), "{asked:?}");
        assert_eq!(held_names(env, &env.last(id)), all());
        t.ok("DROP TABLE IF EXISTS public.holder, public.vholder, public.fk_r, public.r CASCADE").await;
    })
    .await;
}
