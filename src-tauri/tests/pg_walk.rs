//! PostgreSQL: the query that follows what depends on what before a `DROP … CASCADE`
//! (`backup::before::walk_sql`) looks up each object's edges by index. Its first form
//! (`backup::old_walk`, debug builds only) joined the whole of `pg_depend` at every step and
//! took seconds on big catalogs. Both run here on the same database, from every kind of start
//! the backup sends (types, domains, functions, schemas, tables, views, extensions, access
//! methods), and must give the same rows, in the same order.
//!
//! The database holds what the walk has to follow: composite types nested deep (one level an
//! array), a domain over one of them, a chain of row types from a table, views on views and a
//! column of a view's row type, a `BEGIN ATOMIC` function, functions used by a generated
//! column, a default, an index, a trigger, a policy and a rule, an enum and a domain over it,
//! partitions and inheritance children in other schemas, an extension with a table of its own
//! and a column elsewhere of its type (also once that type has been moved to another schema),
//! and a table access method.
//!
//! Also the two plans that depend on an extension's members being followed back to the
//! extension: `DROP SCHEMA public CASCADE` where the extension's own table is in `public` (the
//! extension goes, so a column of its type elsewhere goes), and `DROP SCHEMA s CASCADE` where
//! s holds a type of the extension moved there.
//!
//! Needs `TEST_PG_SCRATCH_URL` (a superuser: making an access method needs one).
#![cfg(debug_assertions)]

mod backup_common;

use std::time::{Duration, Instant};

use backup_common::*;
use db_client_lib::backup::before::{walk_sql, Mode};
use db_client_lib::backup::old_walk;
use db_client_lib::store::config::ConnectionConfig;

/// A database of its own, dropped when `body` is over, also when it fails.
async fn scratch_db(name: &str, body: impl std::ops::AsyncFnOnce(&Env, &str, &str)) {
    use futures_util::FutureExt;
    let Some(url) = std::env::var("TEST_PG_SCRATCH_URL").ok().filter(|u| !u.is_empty()) else {
        return skipped(name, "TEST_PG_SCRATCH_URL not set");
    };
    let env = Env::new();
    let (cfg, pw) = pg_from(&url).unwrap();
    let admin = env.add(cfg.clone(), pw.clone()).await;
    let db = format!("walk_{}", short());
    let id = env.add(ConnectionConfig { id: String::new(), database: Some(db.clone()), ..cfg }, pw).await;
    env.tab(&admin).await.ok(&format!("CREATE DATABASE {db}")).await;
    let r = std::panic::AssertUnwindSafe(body(&env, &id, &db)).catch_unwind().await;
    env.tab(&admin).await.ok(&format!("DROP DATABASE {db} WITH (FORCE)")).await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

fn fixture() -> Vec<String> {
    let mut v: Vec<String> = [
        "CREATE SCHEMA tys",
        "CREATE SCHEMA app",
        "CREATE SCHEMA ext",
        "CREATE SCHEMA am_s",
        "CREATE SCHEMA parts",
        "CREATE SCHEMA kids",
        "CREATE SCHEMA fns",
        "CREATE SCHEMA empty_s",
        // Composite types nested 40 deep, the innermost in tys, c7 holding an array of c6.
        "CREATE TYPE tys.c1 AS (a int, b text)",
    ]
    .map(String::from)
    .to_vec();
    for i in 2..=40 {
        let inner = match i {
            2 => "tys.c1".to_owned(),
            7 => "public.c6[]".to_owned(),
            _ => format!("public.c{}", i - 1),
        };
        v.push(format!("CREATE TYPE public.c{i} AS (x {inner}, n{i} int)"));
    }
    v.extend(
        [
            "CREATE TABLE public.n6 (id int PRIMARY KEY, v public.c6, keep text)",
            "CREATE TABLE public.n40 (id int PRIMARY KEY, v public.c40, keep text)",
            "CREATE DOMAIN public.d10 AS public.c10",
            "CREATE TABLE app.dn (id int PRIMARY KEY, v public.d10, keep text)",
            // A table's row type, wrapped 8 deep, then a column of the last.
            "CREATE TABLE public.r (id int PRIMARY KEY, v text)",
            "INSERT INTO public.r VALUES (1, 'r1')",
            "CREATE TYPE public.w1 AS (x public.r, n int)",
        ]
        .map(String::from),
    );
    for i in 2..=8 {
        v.push(format!("CREATE TYPE public.w{i} AS (x public.w{}, n int)", i - 1));
    }
    v.extend(
        [
            "CREATE TABLE app.holder (id int PRIMARY KEY, v public.w8, keep text)",
            "CREATE TABLE app.fk_r (id int PRIMARY KEY, r_id int REFERENCES public.r (id))",
            // Views on views, a column of a view's row type.
            "CREATE VIEW public.v1 AS SELECT id, v FROM public.r",
            "CREATE VIEW public.v2 AS SELECT id, v FROM public.v1",
            "CREATE VIEW app.v3 AS SELECT id FROM public.v2",
            "CREATE TABLE app.vholder (id int PRIMARY KEY, w public.v2, keep text)",
            // An enum and a domain over it.
            "CREATE TYPE tys.mood AS ENUM ('calm', 'busy')",
            "CREATE DOMAIN public.mood2 AS tys.mood",
            "CREATE TABLE app.uses_types (id int PRIMARY KEY, m tys.mood, m2 public.mood2, keep text)",
            // Functions: a body read at creation, a generated column, a default, an index.
            "CREATE FUNCTION fns.atomic_f(i int) RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT i + (SELECT count(*)::int FROM public.r); END",
            "CREATE TABLE app.uses_atomic (id int PRIMARY KEY, v int DEFAULT fns.atomic_f(1))",
            "CREATE FUNCTION fns.dbl(i int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT i * 2'",
            "CREATE FUNCTION fns.dflt() RETURNS text LANGUAGE sql AS 'SELECT ''d''::text'",
            "CREATE TABLE app.uses_fns (id int PRIMARY KEY, g int GENERATED ALWAYS AS (fns.dbl(id)) STORED, t text DEFAULT fns.dflt())",
            "CREATE TABLE app.indexed (id int PRIMARY KEY)",
            "CREATE INDEX indexed_dbl ON app.indexed (fns.dbl(id))",
            // A trigger, a policy, a rule.
            "CREATE FUNCTION fns.trg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'",
            "CREATE TABLE app.trg_t (id int PRIMARY KEY)",
            "CREATE TRIGGER trg_t_before BEFORE INSERT ON app.trg_t FOR EACH ROW EXECUTE FUNCTION fns.trg()",
            "CREATE TABLE app.pol_t (id int PRIMARY KEY)",
            "CREATE POLICY pol_t_dbl ON app.pol_t USING (fns.dbl(id) > 0)",
            "CREATE TABLE app.rule_t (id int PRIMARY KEY)",
            "CREATE RULE rule_t_big AS ON UPDATE TO app.rule_t WHERE fns.dbl(NEW.id) > 100 DO INSTEAD NOTHING",
            // Partitions and inheritance children in other schemas.
            "CREATE TABLE public.ev (id int, at int) PARTITION BY RANGE (at)",
            "CREATE TABLE parts.ev1 PARTITION OF public.ev FOR VALUES FROM (0) TO (10)",
            "CREATE TABLE public.ev2 PARTITION OF public.ev FOR VALUES FROM (10) TO (20)",
            "CREATE TABLE public.par (id int)",
            "CREATE TABLE kids.k1 (extra text) INHERITS (public.par)",
            // An extension with a table of its own, and a column elsewhere of its type.
            "CREATE EXTENSION hstore SCHEMA ext",
            "CREATE TABLE public.ext_member (id int PRIMARY KEY, v text)",
            "INSERT INTO public.ext_member VALUES (1, 'member-row')",
            "ALTER EXTENSION hstore ADD TABLE public.ext_member",
            "CREATE TABLE app.uses_h (id int PRIMARY KEY, h ext.hstore, keep text)",
            "INSERT INTO app.uses_h VALUES (1, 'a=>1', 'kept')",
            // A table access method.
            "CREATE ACCESS METHOD heap2 TYPE TABLE HANDLER heap_tableam_handler",
            "CREATE TABLE am_s.amt2 (id int PRIMARY KEY) USING heap2",
            "CREATE TABLE app.am_t (id int PRIMARY KEY) USING heap2",
        ]
        .map(String::from),
    );
    v
}

fn ty(name: &str) -> String {
    format!("SELECT 'pg_type'::regclass::oid, to_regtype('{name}')::oid")
}
fn func(sig: &str) -> String {
    format!("SELECT 'pg_proc'::regclass::oid, to_regprocedure('{sig}')::oid")
}
fn schemas(names: &[&str]) -> String {
    let names = names.iter().map(|n| format!("'{n}'")).collect::<Vec<_>>().join(", ");
    format!("SELECT 'pg_namespace'::regclass::oid, oid FROM pg_namespace WHERE nspname IN ({names})")
}
fn table(name: &str) -> String {
    format!("SELECT 'pg_class'::regclass::oid, to_regclass('{name}')::oid")
}
fn extension(name: &str) -> String {
    format!("SELECT 'pg_extension'::regclass::oid, oid FROM pg_extension WHERE extname = '{name}'")
}
fn access_method(name: &str) -> String {
    format!("SELECT 'pg_am'::regclass::oid, oid FROM pg_am WHERE amname = '{name}'")
}

/// `(label, starts, skipped schemas)`.
fn cases() -> Vec<(&'static str, Vec<String>, Vec<&'static str>)> {
    vec![
        ("type tys.c1", vec![ty("tys.c1")], vec![]),
        ("type public.c20", vec![ty("public.c20")], vec![]),
        ("types tys.c1 and public.c3", vec![ty("tys.c1"), ty("public.c3")], vec![]),
        ("domain public.d10", vec![ty("public.d10")], vec![]),
        ("type public.w1", vec![ty("public.w1")], vec![]),
        ("enum tys.mood", vec![ty("tys.mood")], vec![]),
        ("extension type", vec![ty("ext.hstore")], vec![]),
        ("type not there", vec![ty("public.nothere")], vec![]),
        ("function fns.dbl(int)", vec![func("fns.dbl(int)")], vec![]),
        ("function fns.dflt()", vec![func("fns.dflt()")], vec![]),
        ("function fns.atomic_f(int)", vec![func("fns.atomic_f(int)")], vec![]),
        ("function fns.trg()", vec![func("fns.trg()")], vec![]),
        ("schema tys", vec![schemas(&["tys"])], vec!["tys"]),
        ("schema public", vec![schemas(&["public"])], vec!["public"]),
        ("schema fns", vec![schemas(&["fns"])], vec!["fns"]),
        ("schema ext", vec![schemas(&["ext"])], vec!["ext"]),
        ("schema am_s", vec![schemas(&["am_s"])], vec!["am_s"]),
        ("schema parts", vec![schemas(&["parts"])], vec!["parts"]),
        ("schema empty_s", vec![schemas(&["empty_s"])], vec!["empty_s"]),
        ("schema not there", vec![schemas(&["nothere"])], vec!["nothere"]),
        ("schemas public and app", vec![schemas(&["public", "app"])], vec!["public", "app"]),
        ("table public.r", vec![table("public.r")], vec![]),
        ("table public.ev", vec![table("public.ev")], vec![]),
        ("table public.par", vec![table("public.par")], vec![]),
        ("table public.ext_member", vec![table("public.ext_member")], vec![]),
        ("view public.v1", vec![table("public.v1")], vec![]),
        ("extension hstore", vec![extension("hstore")], vec![]),
        ("extension plpgsql", vec![extension("plpgsql")], vec![]),
        ("extension not installed", vec![extension("nothere")], vec![]),
        ("access method heap2", vec![access_method("heap2")], vec![]),
    ]
}

/// Runs every case both ways; the rows of each, as `schema.name rows_lost`.
async fn compare(t: &Tab<'_>, round: &str) -> Vec<(String, Vec<String>)> {
    let (mut old_time, mut new_time) = (Duration::ZERO, Duration::ZERO);
    let mut out = Vec::new();
    for (label, starts, skip) in cases() {
        let skip: Vec<String> = skip.iter().map(|s| s.to_string()).collect();
        let at = Instant::now();
        let old = t.rows(&old_walk::walk_sql(&starts, &skip)).await;
        old_time += at.elapsed();
        let at = Instant::now();
        let new = t.rows(&walk_sql(&starts, &skip)).await;
        new_time += at.elapsed();
        assert_eq!(new, old, "{round}, {label}: the two queries differ");
        out.push((label.to_owned(), new.iter().map(|r| format!("{}.{} {}", r[0], r[1], r[2])).collect()));
    }
    eprintln!("{round}: old {old_time:?}, new {new_time:?}");
    for (label, rows) in &out {
        eprintln!("  {label}: {rows:?}");
    }
    out
}

fn of<'a>(found: &'a [(String, Vec<String>)], label: &str) -> &'a [String] {
    &found.iter().find(|(l, _)| l == label).unwrap().1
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

#[tokio::test]
async fn the_walk_by_index_finds_what_the_whole_join_found() {
    scratch_db("the_walk_by_index_finds_what_the_whole_join_found", async |env, id, _db| {
        let t = env.tab(id).await;
        for sql in fixture() {
            t.ok(&sql).await;
        }
        let found = compare(&t, "extension type in ext").await;
        // The fixture reaches what it was built for (not two empty answers).
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(of(&found, "type tys.c1"), s(&["app.dn t", "public.n40 t", "public.n6 t"]));
        assert_eq!(of(&found, "table public.r"), s(&["app.fk_r f", "app.holder t", "app.uses_atomic f", "app.vholder t", "public.r t"]));
        assert_eq!(of(&found, "function fns.dbl(int)"), s(&["app.indexed f", "app.pol_t f", "app.rule_t f", "app.uses_fns t"]));
        assert_eq!(of(&found, "function fns.trg()"), s(&["app.trg_t f"]));
        assert_eq!(of(&found, "enum tys.mood"), s(&["app.uses_types t"]));
        // Partitions and inheritance children elsewhere aren't the walk's: the plan finds them
        // with the tables of the schema (below).
        assert_eq!(of(&found, "schema public"), s(&["app.dn t", "app.fk_r f", "app.holder t", "app.uses_atomic f", "app.uses_h t", "app.uses_types t", "app.vholder t"]));
        assert_eq!(of(&found, "extension hstore"), s(&["app.uses_h t", "public.ext_member t"]));
        assert_eq!(of(&found, "access method heap2"), s(&["am_s.amt2 t", "app.am_t t"]));
        for empty in ["type not there", "schema empty_s", "schema not there", "extension not installed"] {
            assert!(of(&found, empty).is_empty(), "{empty}: {:?}", of(&found, empty));
        }

        // The extension's own table is in public: dropping public drops the extension, and
        // the column of its type in app with it.
        let (mode, tables) = planned(env, &t, "DROP SCHEMA public CASCADE").await;
        assert_eq!(mode, Mode::Tables);
        for want in ["app.uses_h", "public.ext_member", "app.holder", "kids.k1", "parts.ev1"] {
            assert!(tables.iter().any(|x| x == want), "{want} not backed up whole: {tables:?}");
        }

        // A type of the extension moved to another schema: dropping that schema drops the
        // whole extension, its own table in public too.
        t.ok("ALTER TYPE ext.hstore SET SCHEMA am_s").await;
        let found = compare(&t, "extension type moved to am_s").await;
        assert_eq!(of(&found, "schema am_s"), s(&["app.uses_h t", "public.ext_member t"]));
        let (mode, tables) = planned(env, &t, "DROP SCHEMA am_s CASCADE").await;
        assert_eq!(mode, Mode::Tables);
        assert_eq!(tables, s(&["am_s.amt2", "app.uses_h", "public.ext_member"]));
    })
    .await;
}
