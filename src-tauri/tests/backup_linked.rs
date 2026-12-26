//! No restore and no undo may lose a row for good, also
//! in a table no backup had so far, three levels down. Every case looks at *every* table of the
//! database before and after the restore and after the undo, not only at the ones backed up.
//! The cases try to make a restore or an undo lose rows.
#![allow(clippy::all, clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::disallowed_methods)]

mod backup_common;
use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::model::Entry;
use db_client_lib::backup::restore::{rows_to_delete, Outcome, Preview, Request};
use db_client_lib::commands::backup::{backup_preview_in, backup_restore_in, backup_undo_in, backup_undo_preview_in};
use db_client_lib::commands::edit::save_with;
use db_client_lib::drivers::{DbKind, TableRef};
use db_client_lib::edit::{CellValue, Change, EditValue, SetValue};
use db_client_lib::error::DbError;
use db_client_lib::value::Cell;

const KINDS: [DbKind; 3] = [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql];

/// `tables`: children first. `[sqlite]` / `[nomysql]` in a name: where it runs.
struct C { name: &'static str, tables: &'static [&'static str], setup: &'static [&'static str], change: &'static str, between: &'static [&'static str] }
const fn c(name: &'static str, tables: &'static [&'static str], setup: &'static [&'static str], change: &'static str, between: &'static [&'static str]) -> C { C { name, tables, setup, change, between } }
const P: &str = "CREATE TABLE n115_p(k varchar(9) PRIMARY KEY, v int)";
const P0: &str = "INSERT INTO n115_p VALUES('a',1),('c',3)";
const CH: &str = "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), x int, FOREIGN KEY(p) REFERENCES n115_p(k) ON UPDATE CASCADE ON DELETE CASCADE)";
const CH0: &str = "INSERT INTO n115_c VALUES(1,'a',1),(2,'c',2)";
const G: &str = "CREATE TABLE n115_g(id int PRIMARY KEY, c int, n varchar(9), FOREIGN KEY(c) REFERENCES n115_c(id) ON DELETE CASCADE)";
const G0: &str = "INSERT INTO n115_g VALUES(10,1,'g1'),(20,2,'g2'),(21,2,'g3')";
const GN: &str = "CREATE TABLE n115_g(id int PRIMARY KEY, c int, n varchar(9), FOREIGN KEY(c) REFERENCES n115_c(id) ON DELETE SET NULL)";
const CS: &str = "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), x int, FOREIGN KEY(p) REFERENCES n115_p(k) ON UPDATE CASCADE ON DELETE SET NULL)";
const CK: &str = "CREATE TABLE n115_c(k varchar(9), n int, x int, PRIMARY KEY(k,n), FOREIGN KEY(k) REFERENCES n115_p(k) ON UPDATE CASCADE ON DELETE CASCADE)";
const CK0: &str = "INSERT INTO n115_c VALUES('a',1,5),('c',1,6),('c',2,7)";
const JN: &str = "CREATE TABLE n115_c(k varchar(9), n int, PRIMARY KEY(k,n), FOREIGN KEY(k) REFERENCES n115_p(k) ON UPDATE CASCADE ON DELETE CASCADE)";
const JN0: &str = "INSERT INTO n115_c VALUES('a',1),('c',1),('c',2)";
const GK: &str = "CREATE TABLE n115_g(k varchar(9), n int, m int, y int, PRIMARY KEY(k,n,m), FOREIGN KEY(k,n) REFERENCES n115_c(k,n) ON UPDATE CASCADE ON DELETE CASCADE)";
const GK0: &str = "INSERT INTO n115_g VALUES('a',1,1,0),('c',1,1,8),('c',2,1,9)";
const T3: &[&str] = &["n115_g", "n115_c", "n115_p"];
const T2: &[&str] = &["n115_c", "n115_p"];
const KV: &str = "UPDATE n115_p SET k='z', v=30 WHERE k='c'";
const K: &str = "UPDATE n115_p SET k='z' WHERE k='c'";
const SELF: &str = "CREATE TABLE n115_p(k varchar(9) PRIMARY KEY, up varchar(9), v int, FOREIGN KEY(up) REFERENCES n115_p(k) ON UPDATE CASCADE ON DELETE CASCADE)";
const CASES: &[C] = &[
    c("grandchild cascade, key+v", T3, &[P, CH, G, P0, CH0, G0], KV, &[]),
    c("grandchild cascade, key only", T3, &[P, CH, G, P0, CH0, G0], K, &[]),
    c("grandchild cascade, whole table", T3, &[P, CH, G, P0, CH0, G0], "UPDATE n115_p SET k=CONCAT_K, v=v+1", &[]),
    c("grandchild set null, key+v", T3, &[P, CH, GN, P0, CH0, G0], KV, &[]),
    c("child set null + grandchild", T3, &[P, CS, G, P0, CH0, G0], KV, &[]),
    c("new grandchild since", T3, &[P, CH, G, P0, CH0, G0], KV, &["INSERT INTO n115_g VALUES(99,2,'theirs')"]),
    c("new child+grandchild since", T3, &[P, CH, G, P0, CH0, G0], KV, &["INSERT INTO n115_c VALUES(9,'z',9)", "INSERT INTO n115_g VALUES(99,9,'theirs')"]),
    c("self tree, two levels", &["n115_p"], &[SELF, "INSERT INTO n115_p VALUES('a',NULL,1),('c','a',3),('d','c',4),('e','d',5),('f','e',6)"], KV, &[]),
    c("self tree, key only", &["n115_p"], &[SELF, "INSERT INTO n115_p VALUES('a',NULL,1),('c','a',3),('d','c',4),('e','d',5),('f','e',6)"], K, &[]),
    c("stranger took new key, key+v", T3, &[P, CH, G, P0, CH0, G0], KV, &["DELETE FROM n115_p WHERE k='z'", "INSERT INTO n115_p VALUES('z',999)", "INSERT INTO n115_c VALUES(9,'z',9)", "INSERT INTO n115_g VALUES(99,9,'theirs')"]),
    c("stranger took new key, key only", T3, &[P, CH, G, P0, CH0, G0], K, &["DELETE FROM n115_p WHERE k='z'", "INSERT INTO n115_p VALUES('z',999)", "INSERT INTO n115_c VALUES(9,'z',9)", "INSERT INTO n115_g VALUES(99,9,'theirs')"]),
    c("unrelated new rows", T3, &[P, CH, G, P0, CH0, G0], KV, &["INSERT INTO n115_p VALUES('n',7)", "INSERT INTO n115_c VALUES(9,'n',9)", "INSERT INTO n115_g VALUES(99,9,'theirs')", "UPDATE n115_c SET x=77 WHERE id=1"]),
    c("child key holds fk, key only", T2, &[P, CK, P0, CK0], K, &[]),
    c("child key holds fk, key+v", T2, &[P, CK, P0, CK0], KV, &[]),
    c("child key only columns, key only", T2, &[P, JN, P0, JN0], K, &[]),
    c("child key only columns, key+v", T2, &[P, JN, P0, JN0], KV, &[]),
    c("three levels of keys, key only", T3, &[P, CK, GK, P0, CK0, GK0], K, &[]),
    c("three levels of keys, key+v", T3, &[P, CK, GK, P0, CK0, GK0], KV, &[]),
    c("child key, child edited since", T2, &[P, CK, P0, CK0], K, &["UPDATE n115_c SET x=66 WHERE k='z' AND n=1"]),
    c("child key, child edited since, key+v", T2, &[P, CK, P0, CK0], KV, &["UPDATE n115_c SET x=66 WHERE k='z' AND n=1"]),
    c("child key, repointed since", T2, &[P, CK, P0, CK0], K, &["UPDATE n115_c SET k='a' WHERE k='z' AND n=2"]),
    c("child repointed since", T2, &[P, CH, P0, CH0], K, &["UPDATE n115_c SET p='a' WHERE id=2"]),
    c("child key, stranger parent+same child", T2, &[P, CK, P0, CK0], K, &["DELETE FROM n115_p WHERE k='z'", "INSERT INTO n115_p VALUES('z',999)", "INSERT INTO n115_c VALUES('z',1,6),('z',5,5)"]),
    c("child key, stranger parent+other child", T2, &[P, CK, P0, CK0], K, &["DELETE FROM n115_p WHERE k='z'", "INSERT INTO n115_p VALUES('z',999)", "INSERT INTO n115_c VALUES('z',1,60),('z',5,5)"]),
    c("two parents", &["n115_c", "n115_q", "n115_p"], &[P, "CREATE TABLE n115_q(k varchar(9) PRIMARY KEY, v int)", "CREATE TABLE n115_c(p varchar(9), q varchar(9), x int, PRIMARY KEY(p,q), FOREIGN KEY(p) REFERENCES n115_p(k) ON UPDATE CASCADE ON DELETE CASCADE, FOREIGN KEY(q) REFERENCES n115_q(k) ON UPDATE CASCADE ON DELETE CASCADE)", P0, "INSERT INTO n115_q VALUES('a',1),('c',3)", "INSERT INTO n115_c VALUES('a','c',1),('c','c',2),('c','a',3)"], K, &["UPDATE n115_q SET k='zz' WHERE k='c'"]),
    c("two parents key+v", &["n115_c", "n115_q", "n115_p"], &[P, "CREATE TABLE n115_q(k varchar(9) PRIMARY KEY, v int)", "CREATE TABLE n115_c(p varchar(9), q varchar(9), x int, PRIMARY KEY(p,q), FOREIGN KEY(p) REFERENCES n115_p(k) ON UPDATE CASCADE ON DELETE CASCADE, FOREIGN KEY(q) REFERENCES n115_q(k) ON UPDATE CASCADE ON DELETE CASCADE)", P0, "INSERT INTO n115_q VALUES('a',1),('c',3)", "INSERT INTO n115_c VALUES('a','c',1),('c','c',2),('c','a',3)"], KV, &[]),
    c("swap via third key", T2, &[P, CK, P0, CK0], "UPDATE n115_p SET k='z' WHERE k='c'", &["UPDATE n115_p SET k='c' WHERE k='a'", "UPDATE n115_p SET k='a' WHERE k='z'"]),
    c("unique in the way", T3, &["CREATE TABLE n115_p(k varchar(9) PRIMARY KEY, v int, u varchar(9) UNIQUE)", CH, G, "INSERT INTO n115_p VALUES('a',1,'A'),('c',3,'C')", CH0, G0], KV, &[]),
    c("restrict child of stranger", &["n115_r", "n115_c", "n115_p"], &[P, CH, "CREATE TABLE n115_r(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(k))", P0, CH0], KV, &["INSERT INTO n115_r VALUES(5,'z')"]),
    c("restrict grandchild", T3, &[P, CH, "CREATE TABLE n115_g(id int PRIMARY KEY, c int, n varchar(9), FOREIGN KEY(c) REFERENCES n115_c(id))", P0, CH0, G0], KV, &[]),
    c("other fk from grandchild table", &["n115_g", "n115_c", "n115_p"], &[P, CH, "CREATE TABLE n115_g(id int PRIMARY KEY, c int, p varchar(9), FOREIGN KEY(c) REFERENCES n115_c(id) ON DELETE CASCADE, FOREIGN KEY(p) REFERENCES n115_p(k) ON UPDATE CASCADE ON DELETE SET NULL)", P0, CH0, "INSERT INTO n115_g VALUES(10,1,'a'),(20,2,'a'),(21,2,'c')"], KV, &[]),
    c("no key child", T2, &[P, "CREATE TABLE n115_c(p varchar(9), x int, FOREIGN KEY(p) REFERENCES n115_p(k) ON UPDATE CASCADE ON DELETE CASCADE)", P0, "INSERT INTO n115_c VALUES('a',1),('c',2),('c',2)"], KV, &[]),
    c("delete rows (untouched path)", T3, &[P, CH, G, P0, CH0, G0], "DELETE FROM n115_p WHERE k='c'", &["INSERT INTO n115_p VALUES('n',7)"]),
    c("update value (untouched path)", T3, &[P, CH, G, P0, CH0, G0], "UPDATE n115_p SET v=9 WHERE k='c'", &["INSERT INTO n115_p VALUES('n',7)"]),
    c("whole value (untouched path)", T3, &[P, CH, G, P0, CH0, G0], "UPDATE n115_p SET v=9", &["INSERT INTO n115_p VALUES('n',7)", "INSERT INTO n115_c VALUES(9,'n',9)", "INSERT INTO n115_g VALUES(99,9,'theirs')"]),
    c("column dropped since", T2, &[P, CH, P0, CH0], KV, &["ALTER TABLE n115_p DROP COLUMN v"]),
    c("column dropped since, key only", T2, &[P, CH, P0, CH0], K, &["ALTER TABLE n115_p DROP COLUMN v"]),
    c("case only + v", T2, &[P, CH, P0, CH0], "UPDATE n115_p SET k='C', v=30 WHERE k='c'", &[]),
    c("int key text child", T2, &["CREATE TABLE n115_p(k int PRIMARY KEY, v int)", "CREATE TABLE n115_c(k int, n int, x int, PRIMARY KEY(k,n), FOREIGN KEY(k) REFERENCES n115_p(k) ON UPDATE CASCADE ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,1),(3,3)", "INSERT INTO n115_c VALUES(1,1,5),(3,1,6)"], "UPDATE n115_p SET k=30 WHERE k=3", &["DELETE FROM n115_p WHERE k=30", "INSERT INTO n115_p VALUES(30,30)", "INSERT INTO n115_c VALUES(30,1,66)"]),
    c("AFT whole value", T3, &[P, CH, G, P0, CH0, G0], WV, &[]),
    c("AFT one row value", T3, &[P, CH, G, P0, CH0, G0], "UPDATE n115_p SET v=9 WHERE k='c'", &[]),
    c("AFT unique ref", T3, &[PU, CU, G, PU0, CH0U, G0], "UPDATE n115_p SET v=9 WHERE k='c'", &[]),
    c("AFT two tables only", T2, &[P, CH, P0, CH0], "UPDATE n115_p SET v=9 WHERE k='c'", &[]),
    c("ADD whole: p,c,g cascade", T3, &[P, CH, G, P0, CH0, G0], WV, NEW3),
    c("ADD whole: c cascade, g set null", T3, &[P, CH, GN, P0, CH0, G0], WV, &["INSERT INTO n115_p VALUES('n',7)", "INSERT INTO n115_c VALUES(9,'n',9)", "INSERT INTO n115_g VALUES(99,9,'theirs')"]),
    c("ADD whole: c cascade, g set default [nomysql]", T3, &[P, CH, GD, P0, CH0, G0], WV, NEW3),
    c("ADD whole: c set null, g cascade", T3, &[P, CS, G, P0, CH0, G0], WV, NEW3),
    c("ADD whole: fk to unique column", T3, &[PU, CU, G, PU0, CH0U, G0], WV, NEW3U),
    c("ADD whole: fk to unique column, set null", T3, &[PU, CUN, G, PU0, CH0U, G0], WV, NEW3U),
    c("ADD whole: fk without column names [sqlite]", T3, &[P, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9) REFERENCES n115_p ON UPDATE CASCADE ON DELETE CASCADE, x int)", "CREATE TABLE n115_g(id int PRIMARY KEY, c int REFERENCES n115_c ON DELETE CASCADE, n varchar(9))", P0, CH0, G0], WV, NEW3),
    c("ADD whole: child empty at change", T3, &[P, CH, G, P0], WV, NEW3),
    c("ADD whole: no child, only g direct", T2, &[P, CH, P0], WV, &["INSERT INTO n115_p VALUES('n',7)", "INSERT INTO n115_c VALUES(9,'n',9)"]),
    c("ADD whole: grid order self tree", &["n115_p"], &[SELF, "INSERT INTO n115_p VALUES('a',NULL,1),('c','a',3)"], WV, &["INSERT INTO n115_p VALUES('n',NULL,7)", "INSERT INTO n115_p VALUES('m','n',8)", "INSERT INTO n115_p VALUES('l','m',9)"]),
    c("ADD rows: p,c,g cascade", T3, &[P, CH, G, P0, CH0, G0], KV, NEW3Z),
    c("ADD rows: c cascade, g set null", T3, &[P, CH, GN, P0, CH0, G0], KV, NEW3Z),
    c("ADD rows: c cascade, g set default [nomysql]", T3, &[P, CH, GD, P0, CH0, G0], KV, NEW3Z),
    c("ADD rows: fk to unique column", T3, &[PU, CU, G, PU0, CH0U, G0], "UPDATE n115_p SET k='z', v=30 WHERE k='c'", &["INSERT INTO n115_c VALUES(9,'uc',9)", "INSERT INTO n115_g VALUES(99,9,'theirs')"]),
    c("ADD rows: fk to unique column, set null", T3, &[PU, CUN, G, PU0, CH0U, G0], "UPDATE n115_p SET k='z', v=30 WHERE k='c'", &["INSERT INTO n115_c VALUES(9,'uc',9)", "INSERT INTO n115_g VALUES(99,9,'theirs')"]),
    c("ADD rows: fk without column names [sqlite]", T3, &[P, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9) REFERENCES n115_p ON UPDATE CASCADE ON DELETE CASCADE, x int)", "CREATE TABLE n115_g(id int PRIMARY KEY, c int REFERENCES n115_c ON DELETE CASCADE, n varchar(9))", P0, CH0, G0], KV, NEW3Z),
    c("ADD rows: child has no rows at change", T3, &[P, CH, G, P0], KV, NEW3Z),
    c("ADD rows: fk without on update, child empty", T3, &[P, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), x int, FOREIGN KEY(p) REFERENCES n115_p(k) ON DELETE CASCADE)", G, P0], "UPDATE n115_p SET k='z', v=30 WHERE k='c'", NEW3Z),
    c("ADD undo: deleted rows restored, then new rows", T3, &[P, CH, G, P0, CH0, G0], "DELETE FROM n115_p WHERE k='c'", &[]),
];
const WV: &str = "UPDATE n115_p SET v=9";
const NEW3: &[&str] = &["INSERT INTO n115_p VALUES('n',7)", "INSERT INTO n115_c VALUES(9,'n',9)", "INSERT INTO n115_g VALUES(99,9,'theirs')"];
const NEW3Z: &[&str] = &["INSERT INTO n115_c VALUES(9,'z',9)", "INSERT INTO n115_g VALUES(99,9,'theirs')"];
const GD: &str = "CREATE TABLE n115_g(id int PRIMARY KEY, c int DEFAULT 1, n varchar(9), FOREIGN KEY(c) REFERENCES n115_c(id) ON DELETE SET DEFAULT)";
const PU: &str = "CREATE TABLE n115_p(k varchar(9) PRIMARY KEY, v int, u varchar(9) UNIQUE)";
const PU0: &str = "INSERT INTO n115_p VALUES('a',1,'ua'),('c',3,'uc')";
const CU: &str = "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), x int, FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE CASCADE)";
const CUN: &str = "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), x int, FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE SET NULL)";
const CH0U: &str = "INSERT INTO n115_c VALUES(1,'ua',1),(2,'uc',2)";
const NEW3U: &[&str] = &["INSERT INTO n115_p VALUES('n',7,'un')", "INSERT INTO n115_c VALUES(9,'un',9)", "INSERT INTO n115_g VALUES(99,9,'theirs')"];

type Rows = Vec<Vec<String>>;
type Dump = Vec<(String, Rows)>;

/// Every table of the database, whatever the case or a backup says (PostgreSQL: partitions on
/// their own).
async fn dump(t: &Tab<'_>, kind: DbKind) -> Dump {
    let names = match kind {
        DbKind::Sqlite => "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY 1",
        DbKind::Postgres => "SELECT relname FROM pg_class WHERE relkind = 'r' AND relnamespace = 'public'::regnamespace ORDER BY 1",
        _ => "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = database() ORDER BY 1",
    };
    let mut out = vec![];
    for n in t.rows(names).await {
        let mut r = t.rows(&format!("SELECT * FROM {}{}", if kind == DbKind::Postgres { "ONLY " } else { "" }, n[0])).await;
        r.sort();
        out.push((n[0].clone(), r));
    }
    out
}

fn of<'d>(d: &'d Dump, t: &str) -> &'d Rows {
    &d.iter().find(|(n, _)| n == t).unwrap_or_else(|| panic!("no table {t}")).1
}

fn gone<'a>(a: &'a Rows, b: &Rows) -> Vec<&'a Vec<String>> {
    let mut left = b.clone();
    a.iter().filter(|r| left.iter().position(|x| x == *r).map(|i| left.remove(i)).is_none()).collect()
}

fn diff(a: &Dump, b: &Dump) -> String {
    let d = |x: &Rows, y: &Rows, n: &str| (x != y).then(|| format!("{n}: -{:?} +{:?}", gone(x, y), gone(y, x)));
    a.iter().filter_map(|(n, x)| d(x, of(b, n), n)).collect::<Vec<_>>().join("; ")
}

async fn drop_all(t: &Tab<'_>, kind: DbKind) {
    match kind {
        DbKind::Sqlite => t.ok("PRAGMA foreign_keys = OFF").await,
        DbKind::Mysql => t.ok("SET foreign_key_checks = 0").await,
        _ => {}
    }
    let names = match kind {
        DbKind::Postgres => t.rows("SELECT relname FROM pg_class WHERE relkind IN ('r','p') AND NOT relispartition AND relnamespace = 'public'::regnamespace").await,
        _ => dump(t, kind).await.into_iter().map(|(n, _)| vec![n]).collect(),
    };
    for n in names {
        t.ok(&format!("DROP TABLE IF EXISTS {}{}", n[0], if kind == DbKind::Postgres { " CASCADE" } else { "" })).await;
    }
    match kind {
        DbKind::Sqlite => t.ok("PRAGMA foreign_keys = ON").await,
        DbKind::Mysql => t.ok("SET foreign_key_checks = 1").await,
        _ => {}
    }
}

fn entry(env: &Env, id: &str, before: &str) -> Entry {
    env.list(id).into_iter().find(|e| e.id == before).unwrap()
}

/// What the preview says goes along with the deleted rows, in the cards and the question.
fn said_linked(p: &Preview) -> Vec<String> {
    let n = |s: &String| s.rsplit('.').next().unwrap().to_owned();
    p.tables.iter().filter(|t| t.selected).flat_map(|t| t.cascade.iter().filter(|c| c.action != "restrict").map(|c| n(&c.table)).chain(t.cascade_further.iter().map(n)).collect::<Vec<_>>()).collect()
}

/// A restore (or undo) that went through: nothing is lost without a word or without a backup.
fn check_restored(what: &str, p: &Preview, now: &Dump, after: &Dump, saved: &Entry, o: &Outcome) {
    let said = said_linked(p);
    for (n, x) in now {
        let lost = gone(x, of(after, n));
        if lost.is_empty() {
            continue;
        }
        assert!(saved.tables.iter().any(|t| &t.name == n && !t.partial && !t.structure_only && t.rows == x.len() as u64), "{what}: {n} lost {lost:?}, not (whole) in the backup made first: {:?}", saved.tables);
        let card = p.tables.iter().find(|t| t.selected && &t.name == n);
        let fewer = x.len() > of(after, n).len();
        match card {
            // A card that keeps the others' rows says so when a foreign key may take some.
            Some(c) if c.partial.is_some() && fewer => assert!(!c.linked_from.is_empty(), "{what}: {n} lost rows its card says stay: {lost:?}"),
            Some(_) => {}
            // (Rows that go back to the old key take the ones pointing at them along.)
            None if p.tables.iter().any(|t| t.keys_back.unwrap_or(0) > 0) && !fewer => {}
            None => {
                assert!(said.contains(n), "{what}: {n} lost {lost:?}, the preview didn't say: {said:?}");
                assert!(o.linked.iter().any(|l| l.rsplit('.').next() == Some(n)), "{what}: {n} lost {lost:?}, the result doesn't say: {:?}", o.linked);
            }
        }
    }
    for l in &o.linked {
        let n = l.rsplit('.').next().unwrap();
        assert_ne!(of(now, n), of(after, n), "{what}: the result says rows of {n} went or changed");
    }
}

/// The default undo (what wasn't there goes), like the interface: preview, its number, undo.
/// The database's own words and the transaction as it was, for a failure (a 25P02 seen once on
/// Windows left nothing else to go on).
fn told(e: &DbError) -> String {
    let tx = e.data.as_ref().and_then(|d| d.get("tx")).map(|t| t.to_string()).unwrap_or_else(|| "-".into());
    format!("{} [code {:?}] detail {:?} hint {:?} tx {tx} data {:?}", e.message, e.code, e.detail, e.hint, e.data)
}

async fn undo(env: &Env, id: &str, before: &str) -> (Preview, Result<Outcome, DbError>) {
    let p = backup_undo_preview_in(&env.state, id, before, true).await.unwrap_or_else(|e| panic!("undo preview: {}", told(&e)));
    let n = rows_to_delete(&p);
    let r = backup_undo_in(&env.state, id, before, true, None, Some(n), true).await;
    (p, r)
}

async fn restore(env: &Env, req: &Request) -> (Preview, Result<Outcome, DbError>) {
    let p = backup_preview_in(&env.state, req).await.unwrap_or_else(|e| panic!("preview: {}", told(&e)));
    let req = Request { confirm_rows: Some(rows_to_delete(&p)), confirm_uncounted: true, ..req.clone() };
    let r = backup_restore_in(&env.state, &req).await;
    (p, r)
}

/// Restores the newest backup with the new rows kept (KEEP) and gone (DEL), undoes each, then
/// (AFTER) once more with rows somebody adds after the restore, which the default undo deletes,
/// and that undo is undone as well. `before`: what every table had, when nothing else changed.
async fn three_ways(env: &Env, id: &str, tab: &Tab<'_>, kind: DbKind, what: &str, before: Option<&Dump>, later: &[&str]) {
    let e = env.last(id);
    let now = dump(tab, kind).await;
    for mode in ["KEEP", "DEL", "AFTER"] {
        let what = format!("{what}, {mode}");
        let req = Request { delete_new_rows: mode == "DEL", ..env.request(id, &e) };
        let (p, r) = restore(env, &req).await;
        let after = dump(tab, kind).await;
        let o = match r {
            Ok(o) => o,
            Err(x) => {
                println!("{what}: refused {}", told(&x));
                assert_eq!(after, now, "{what}: refused ({x}) but changed: {}", diff(&now, &after));
                continue;
            }
        };
        let b = o.before_id.clone().unwrap();
        check_restored(&what, &p, &now, &after, &entry(env, id, &b), &o);
        // Every row from before the change is there, in every table.
        for (n, x) in before.into_iter().flatten() {
            assert!(gone(x, of(&after, n)).is_empty(), "{what}: {n} lacks {:?}", gone(x, of(&after, n)));
        }
        for t in p.tables.iter().filter(|t| t.partial.is_some()) {
            assert_eq!(o.tables.iter().find(|d| d.id == t.id).unwrap().deleted, 0, "{what}: some rows of {} are backed up, none is deleted", t.name);
        }
        let mut last = now.clone();
        if mode == "AFTER" {
            for s in later {
                if let Err(e) = tab.run_backup(s, Choice::Skip).await {
                    println!("{what}: {s}: {}", e.message);
                }
            }
            last = dump(tab, kind).await;
        }
        let (up, u) = undo(env, id, &b).await;
        let undone = dump(tab, kind).await;
        let u = match u {
            // Somebody's later row two levels down holds on to one that would go (no ON DELETE
            // action there): the database refuses, and nothing has changed.
            Err(x) if mode == "AFTER" && what.contains("restrict grandchild") => {
                assert_eq!(undone, last, "{what}: refused ({x}) but changed");
                continue;
            }
            u => u.unwrap_or_else(|x| panic!("{what}: undo: {}", told(&x))),
        };
        if mode != "AFTER" {
            assert_eq!(undone, now, "{what}: undone: {}", diff(&now, &undone));
            continue;
        }
        let ub = u.before_id.clone().unwrap();
        check_restored(&format!("{what} undo"), &up, &last, &undone, &entry(env, id, &ub), &u);
        for n in up.tables.iter().filter(|t| t.partial.is_none()) {
            assert_eq!(of(&undone, &n.name), of(&now, &n.name), "{what}: undone");
        }
        // Every table rows were in is in the undo's own backup, all the way down.
        let reached: Vec<&str> = entry(env, id, &ub).tables.iter().map(|t| t.name.clone()).collect::<Vec<_>>().leak().iter().map(String::as_str).collect();
        if rows_to_delete(&up) > 0 {
            for (n, x) in &last {
                assert!(gone(x, of(&undone, n)).is_empty() || reached.contains(&n.as_str()), "{what}: {n} isn't in {reached:?}");
            }
        }
        let (_, r) = undo(env, id, &ub).await;
        r.unwrap_or_else(|x| panic!("{what}: undoing the undo: {}", told(&x)));
        let again = dump(tab, kind).await;
        assert_eq!(again, last, "{what}: the undo undone: {}", diff(&last, &again));
        // Back to the start for the next one.
        undo(env, id, &b).await.1.unwrap();
    }
}

async fn matrix(kind: DbKind) {
    own_db(kind, "backup_linked", async |env, id, _| {
        let only = std::env::var("N115_CASE").unwrap_or_default();
        let (mut ran, mut three) = (0, 0);
        for k in CASES.iter().filter(|c| c.name.contains(&only)) {
            if k.name.contains("[sqlite]") && kind != DbKind::Sqlite || k.name.contains("[nomysql]") && kind == DbKind::Mysql {
                continue;
            }
            let tab = env.tab(id).await;
            for s in k.setup {
                tab.ok(s).await;
            }
            assert_eq!(dump(&tab, kind).await.len(), k.tables.len(), "{}", k.name);
            let before = dump(&tab, kind).await;
            let change = k.change.replace("CONCAT_K", if kind == DbKind::Mysql { "concat(k,'9')" } else { "k||'9'" });
            let what = format!("{kind:?} | {}", k.name);
            if let Err(e) = tab.run_backup(&change, Choice::Auto).await {
                println!("{what}: change refused {:?} {}", e.code, e.message);
                drop_all(&tab, kind).await;
                continue;
            }
            for s in k.between {
                if let Err(e) = tab.run_backup(s, Choice::Skip).await {
                    println!("{what}: {s}: {}", e.message);
                }
            }
            // MySQL's collation says 'c' and 'C' are one key: the row gets its values back, not the
            // letter's case (docs/backup.md 19.5).
            let exact = k.between.is_empty() && !(kind == DbKind::Mysql && k.name.starts_with("case only"));
            let unique = k.setup[0].contains("UNIQUE");
            // Ordinary children (keys to the primary key) are no reason for another question, also
            // when a key goes back.
            if k.setup[0] == P {
                let p = backup_preview_in(&env.state, &env.request(id, &env.last(id))).await.unwrap();
                assert!(p.refused.is_none() && p.tables.iter().all(|t| t.cascade_cleared.is_empty()), "{what}");
            }
            Box::pin(three_ways(env, id, &tab, kind, &what, exact.then_some(&before), if unique { NEW3U } else { NEW3 })).await;
            ran += 1;
            // p, c and g after the restore: the undo's own backup has all three.
            three += u32::from(k.tables == T3 && env.last(id).tables.len() == 3);
            drop_all(&tab, kind).await;
        }
        println!("{kind:?}: {ran} cases, {three} with p, c and g in the last backup");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_row_is_lost_sqlite() {
    matrix(DbKind::Sqlite).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn no_row_is_lost_postgres() {
    matrix(DbKind::Postgres).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn no_row_is_lost_mysql() {
    matrix(DbKind::Mysql).await;
}

/// The undo's own backup has the three levels although the restored one knew only the first
/// (by name).
#[tokio::test(flavor = "multi_thread")]
async fn the_undo_backs_up_every_level() {
    for kind in KINDS {
        own_db(kind, "the_undo_backs_up_every_level", async |env, id, _| {
            let tab = env.tab(id).await;
            for s in [P, CH, G, P0, CH0, G0] {
                tab.ok(s).await;
            }
            tab.run_backup(WV, Choice::Auto).await.unwrap();
            let e = env.last(id);
            assert_eq!(e.tables.len(), 1, "{kind:?}");
            let o = env.restore(&env.request(id, &e)).await;
            assert!(o.linked.is_empty(), "{kind:?}: {:?}", o.linked);
            for s in NEW3 {
                tab.ok(s).await;
            }
            let last = dump(&tab, kind).await;
            let (p, r) = undo(env, id, o.before_id.as_deref().unwrap()).await;
            let tail = |v: &[String]| v.iter().map(|s| s.rsplit('.').next().unwrap().to_owned()).collect::<Vec<_>>();
            let c = &p.tables[0].cascade;
            assert_eq!((c.len(), c[0].rows, c[0].action.as_str()), (1, Some(1), "cascade"), "{kind:?}");
            assert_eq!(tail(&p.tables[0].cascade_further), ["n115_g"], "{kind:?}");
            let r = r.unwrap();
            assert_eq!(tail(&r.linked), ["n115_c", "n115_g"], "{kind:?}");
            let b = entry(env, id, r.before_id.as_deref().unwrap());
            let mut names: Vec<_> = b.tables.iter().map(|t| t.name.as_str()).collect();
            names.sort();
            assert_eq!(names, ["n115_c", "n115_g", "n115_p"], "{kind:?}");
            undo(env, id, &b.id).await.1.unwrap();
            assert_eq!(dump(&tab, kind).await, last, "{kind:?}");
        })
        .await;
    }
}

/// A grid save that changes the key with another column, restored, then undone with everything
/// at its default.
#[tokio::test(flavor = "multi_thread")]
async fn grid_key_and_value_restored_and_undone() {
    for kind in KINDS {
        own_db(kind, "grid_key_and_value_restored_and_undone", async |env, id, db| {
            for (child, grand) in [(CH, G), (CH, GN), (CS, G)] {
                let tab = env.tab(id).await;
                for s in [P, child, grand, P0, CH0, G0] {
                    tab.ok(s).await;
                }
                let before = dump(&tab, kind).await;
                let set = [("k", "z"), ("v", "30")].iter().map(|(c, v)| SetValue { column: (*c).into(), value: EditValue::Text((*v).into()) }).collect();
                let ch = Change::Update { key: vec![CellValue { column: "k".into(), value: Cell::Text("c".into()) }], old: vec![], set };
                let tr = TableRef { database: if kind == DbKind::Sqlite { "main".into() } else { db.into() }, schema: (kind == DbKind::Postgres).then(|| "public".into()), name: "n115_p".into() };
                save_with(&env.state, &tab.sid, &tr, &[ch], false, None, Choice::Auto).await.unwrap();
                assert_eq!(env.last(id).tables.iter().filter(|t| t.name == "n115_g").count(), 0, "{kind:?}: no backup has the third level yet");
                Box::pin(three_ways(env, id, &tab, kind, &format!("{kind:?} grid"), Some(&before), NEW3)).await;
                drop_all(&tab, kind).await;
            }
        })
        .await;
    }
}

/// PostgreSQL: the second level is partitioned, its partitions hold the rows and the third
/// level points at it; then the third level is partitioned too.
#[tokio::test(flavor = "multi_thread")]
async fn partitioned_children_at_the_second_level() {
    own_db(DbKind::Postgres, "partitioned_children_at_the_second_level", async |env, id, _| {
        let kind = DbKind::Postgres;
        for (change, parts) in [(WV, false), (KV, false), ("DELETE FROM n115_p WHERE k = 'c'", false), (WV, true), (KV, true)] {
            let tab = env.tab(id).await;
            for s in [
                P,
                "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9) REFERENCES n115_p(k) ON UPDATE CASCADE ON DELETE CASCADE, x int) PARTITION BY RANGE (id)",
                "CREATE TABLE n115_c_1 PARTITION OF n115_c FOR VALUES FROM (0) TO (5)",
                "CREATE TABLE n115_c_2 PARTITION OF n115_c FOR VALUES FROM (5) TO (100)",
                if parts { "CREATE TABLE n115_g(id int PRIMARY KEY, c int REFERENCES n115_c(id) ON DELETE CASCADE, n varchar(9)) PARTITION BY HASH (id)" } else { G },
                if parts { "CREATE TABLE n115_g_0 PARTITION OF n115_g FOR VALUES WITH (MODULUS 2, REMAINDER 0)" } else { "SELECT 1" },
                if parts { "CREATE TABLE n115_g_1 PARTITION OF n115_g FOR VALUES WITH (MODULUS 2, REMAINDER 1)" } else { "SELECT 1" },
                P0,
                CH0,
                G0,
            ] {
                tab.ok(s).await;
            }
            let before = dump(&tab, kind).await;
            tab.run_backup(change, Choice::Auto).await.unwrap();
            let what = format!("partitions {parts} {change}");
            // Rows in both partitions after the restore; the undo takes one of them.
            Box::pin(three_ways(env, id, &tab, kind, &what, Some(&before), NEW3)).await;
            let mut names: Vec<_> = env.list(id).iter().flat_map(|e| e.tables.iter().map(|t| t.name.clone()).collect::<Vec<_>>()).collect();
            names.sort();
            names.dedup();
            assert!(names.contains(&"n115_c_2".to_owned()) && !names.contains(&"n115_c".to_owned()), "{what}: {names:?}");
            assert!(names.contains(&if parts { "n115_g_1".to_owned() } else { "n115_g".to_owned() }), "{what}: {names:?}");
            drop_all(&tab, kind).await;
        }
    })
    .await;
}

/// Refused: nothing changed, the table is named with a way out; keeping the new rows works.
async fn refused(env: &Env, id: &str, tab: &Tab<'_>, kind: DbKind, what: &str, name: &str) {
    let e = env.last(id);
    let now = dump(tab, kind).await;
    let mut req = Request { delete_new_rows: true, ..env.request(id, &e) };
    let (p, r) = restore(env, &req).await;
    let said = p.refused.unwrap_or_else(|| panic!("{what}: the preview doesn't say"));
    let x = r.expect_err(what);
    println!("{what}: {x}");
    assert_eq!((x.code.as_deref(), &x.message), (Some("BACKUP_LINKED_NOT_SAVED"), &said), "{what}");
    assert!(said.contains(name) && said.contains("“保留”") && said.contains("恢复成新表"), "{what}: {said}");
    assert_eq!(dump(tab, kind).await, now, "{what}: changed");
    assert_eq!(env.last(id).id, e.id, "{what}: a backup of a restore that didn't happen");
    req.delete_new_rows = false;
    let (p, r) = restore(env, &req).await;
    assert_eq!(p.refused, None, "{what}");
    let o = r.unwrap_or_else(|x| panic!("{what}, kept: {}", told(&x)));
    // The undo is refused the same way once there are rows for it to delete.
    let b = o.before_id.unwrap();
    tab.ok("INSERT INTO n115_p VALUES('m',8)").await;
    let now = dump(tab, kind).await;
    let (p, r) = undo(env, id, &b).await;
    assert_eq!(r.expect_err(what).code.as_deref(), Some("BACKUP_LINKED_NOT_SAVED"), "{what}: undo");
    assert!(p.refused.is_some_and(|m| m.contains("“保留”")), "{what}: undo");
    assert_eq!(dump(tab, kind).await, now, "{what}: undo changed something");
    backup_undo_in(&env.state, id, &b, false, None, Some(0), false).await.unwrap_or_else(|x| panic!("{what}: undo, kept: {}", told(&x)));
}

/// Tables that can't be backed up whole: another MySQL database, rows the account can't see,
/// a foreign table, too many tables. Rows there would go with the deleted ones: refused.
#[tokio::test(flavor = "multi_thread")]
async fn refused_when_a_linked_table_cannot_be_backed_up() {
    own_db(DbKind::Mysql, "refused (another database)", async |env, id, db| {
        let tab = env.tab(id).await;
        for s in [P, CH, P0, CH0] {
            tab.ok(s).await;
        }
        tab.ok(&format!("CREATE TABLE {db}_2.far(id int PRIMARY KEY, c int, FOREIGN KEY(c) REFERENCES {db}.n115_c(id) ON DELETE CASCADE)")).await;
        tab.ok(&format!("INSERT INTO {db}_2.far VALUES(1,1)")).await;
        tab.run_backup(WV, Choice::Skip).await.unwrap();
        tab.run_backup("UPDATE n115_p SET v = 8", Choice::Auto).await.unwrap();
        tab.ok("INSERT INTO n115_p VALUES('n',7)").await;
        refused(env, id, &tab, DbKind::Mysql, "another database", &format!("{db}_2.far")).await;
        tab.ok(&format!("DROP TABLE {db}_2.far")).await;
    })
    .await;
    own_db(DbKind::Postgres, "refused (row level security)", async |env, id, db| {
        let tab = env.tab(id).await;
        for s in [P, CH, G, P0, CH0, G0, "ALTER TABLE n115_g ENABLE ROW LEVEL SECURITY", "CREATE POLICY r ON n115_g USING (id = 10)"] {
            tab.ok(s).await;
        }
        // The same database as an account the policy applies to.
        let (cfg, _) = pg_from_env().unwrap();
        tab.ok(&format!("CREATE ROLE {db}_app LOGIN PASSWORD 'n115'")).await;
        tab.ok(&format!("GRANT ALL ON ALL TABLES IN SCHEMA public TO {db}_app")).await;
        tab.ok(&format!("GRANT {db}_app TO current_user")).await;
        for t in ["n115_p", "n115_c"] {
            tab.ok(&format!("ALTER TABLE {t} OWNER TO {db}_app")).await;
        }
        let app = env.add(db_client_lib::store::config::ConnectionConfig { id: String::new(), database: Some(db.into()), user: Some(format!("{db}_app")), ..cfg }, Some("n115".into())).await;
        let t = env.tab(&app).await;
        t.run_backup(WV, Choice::Auto).await.unwrap();
        t.ok("INSERT INTO n115_p VALUES('n',7)").await;
        refused(env, &app, &t, DbKind::Postgres, "row level security", "public.n115_g").await;
        // No right to read it at all.
        tab.ok("ALTER TABLE n115_g DISABLE ROW LEVEL SECURITY").await;
        tab.ok(&format!("REVOKE ALL ON n115_g FROM {db}_app")).await;
        t.run_backup("UPDATE n115_p SET v = 11", Choice::Auto).await.unwrap();
        t.ok("INSERT INTO n115_p VALUES('o',7)").await;
        let now = dump(&tab, DbKind::Postgres).await;
        let e = env.last(&app);
        let (p, r) = restore(env, &Request { delete_new_rows: true, ..env.request(&app, &e) }).await;
        let x = r.unwrap_err();
        assert_eq!(Some(&x.message), p.refused.as_ref());
        println!("no rights: {x}");
        assert_eq!(x.code.as_deref(), Some("BACKUP_LINKED_NOT_SAVED"), "{x}");
        assert!(x.message.contains("public.n115_g"), "{x}");
        assert_eq!(dump(&tab, DbKind::Postgres).await, now, "no rights: changed");
        tab.ok(&format!("REASSIGN OWNED BY {db}_app TO current_user")).await;
        tab.ok(&format!("DROP OWNED BY {db}_app")).await;
    })
    .await;
    own_db(DbKind::Sqlite, "refused (too many tables)", async |env, id, _| {
        let tab = env.tab(id).await;
        for s in [P, P0] {
            tab.ok(s).await;
        }
        for i in 0..1000 {
            tab.ok(&format!("CREATE TABLE many_{i}(id int PRIMARY KEY, p varchar(9) REFERENCES n115_p(k) ON DELETE CASCADE)")).await;
        }
        tab.run_backup(WV, Choice::Auto).await.unwrap();
        tab.ok("INSERT INTO n115_p VALUES('n',7)").await;
        refused(env, id, &tab, DbKind::Sqlite, "too many tables", "太多").await;
    })
    .await;
}

/// A table without a key is emptied and filled again even when nothing was added: the rows
/// pointing at it go, said and backed up. And rows that can't be counted are said without a
/// number (the structure changed, so the new ones aren't known).
#[tokio::test(flavor = "multi_thread")]
async fn whole_tables_and_rows_not_counted() {
    // (SQLite finds such rows by their rowid.)
    for kind in [DbKind::Postgres, DbKind::Mysql] {
        own_db(kind, "whole_tables_and_rows_not_counted", async |env, id, _| {
            let tab = env.tab(id).await;
            for s in ["CREATE TABLE n115_p(k varchar(9) UNIQUE, v int)", CH, G, P0, CH0, G0] {
                tab.ok(s).await;
            }
            tab.run_backup(WV, Choice::Auto).await.unwrap();
            let now = dump(&tab, kind).await;
            let e = env.last(id);
            let (p, r) = restore(env, &env.request(id, &e)).await;
            let t = p.tables.iter().find(|t| t.name == "n115_p").unwrap();
            assert!(t.replaces_all, "{kind:?}");
            assert_eq!(t.cascade.iter().map(|c| (c.rows, c.action.as_str())).collect::<Vec<_>>(), [(Some(2), "cascade")], "{kind:?}");
            assert!(said_linked(&p).contains(&"n115_g".to_owned()), "{kind:?}");
            let o = r.unwrap();
            assert_eq!(o.linked.len(), 2, "{kind:?}: {:?}", o.linked);
            undo(env, id, o.before_id.as_deref().unwrap()).await.1.unwrap();
            assert_eq!(dump(&tab, kind).await, now, "{kind:?}: undone");
            drop_all(&tab, kind).await;
        })
        .await;
    }
    own_db(DbKind::Postgres, "rows not counted", async |env, id, _| {
        let tab = env.tab(id).await;
        for s in [P, CH, G, P0, CH0, G0] {
            tab.ok(s).await;
        }
        tab.run_backup(WV, Choice::Auto).await.unwrap();
        let e = env.last(id);
        tab.ok("ALTER TABLE n115_p ADD COLUMN extra int").await;
        for s in ["INSERT INTO n115_p VALUES('n',7,1)", NEW3[1], NEW3[2]] {
            tab.ok(s).await;
        }
        let now = dump(&tab, DbKind::Postgres).await;
        let (p, r) = restore(env, &Request { delete_new_rows: true, ..env.request(id, &e) }).await;
        assert_eq!(p.tables[0].cascade.iter().map(|c| c.rows).collect::<Vec<_>>(), [None], "said, without a number");
        let o = r.unwrap();
        assert_eq!(o.linked.len(), 2, "{:?}", o.linked);
        let b = entry(env, id, o.before_id.as_deref().unwrap());
        assert_eq!(b.tables.len(), 3);
        undo(env, id, &b.id).await.1.unwrap();
        // (The column comes back last, as it was.)
        assert_eq!(dump(&tab, DbKind::Postgres).await, now);
    })
    .await;
}

/// 小: rows to delete and no number confirmed is refused by the backend too, on every kind.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_needs_the_number_confirmed() {
    for kind in KINDS {
        own_db(kind, "deleting_needs_the_number_confirmed", async |env, id, _| {
            let tab = env.tab(id).await;
            for s in [P, P0] {
                tab.ok(s).await;
            }
            tab.run_backup(WV, Choice::Auto).await.unwrap();
            tab.ok("INSERT INTO n115_p VALUES('n',7)").await;
            let now = dump(&tab, kind).await;
            let req = Request { delete_new_rows: true, ..env.request(id, &env.last(id)) };
            for n in [None, Some(0), Some(2)] {
                let x = backup_restore_in(&env.state, &Request { confirm_rows: n, ..req.clone() }).await.unwrap_err();
                assert_eq!(x.code.as_deref(), Some("BACKUP_CONFIRM_ROWS"), "{kind:?} {n:?}");
                assert_eq!(dump(&tab, kind).await, now, "{kind:?} {n:?}");
            }
            let o = backup_restore_in(&env.state, &Request { confirm_rows: Some(1), ..req }).await.unwrap();
            assert_eq!(o.tables[0].deleted, 1, "{kind:?}");
        })
        .await;
    }
}

const PV: &str = "CREATE TABLE n115_p(id int PRIMARY KEY, u varchar(9) UNIQUE, v int)";
const PV0: &str = "INSERT INTO n115_p VALUES(1,'ua',1),(2,'uc',3)";
const UNEW: &str = "UPDATE n115_p SET u='new' WHERE id=2";
const NULLS: &str = "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE SET NULL ON DELETE CASCADE)";
const CASC: &str = "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9) UNIQUE, FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE CASCADE)";
const LINK: &str = "INSERT INTO n115_c VALUES(9,'new')";

/// A unique column that isn't the key goes back to its old value, and foreign keys
/// pointing at it are cleared (`ON UPDATE SET NULL` / `SET DEFAULT`), one level or two down.
/// Or follow it, which loses them when the old value is NULL. Said before, backed up whole,
/// and the undo brings the values back.
#[tokio::test(flavor = "multi_thread")]
async fn old_values_put_back_clear_foreign_keys() {
    // name, tables, change, since, the tables named, the tables backed up first
    type V = (&'static str, &'static [&'static str], &'static str, &'static [&'static str], &'static [&'static str], &'static [&'static str]);
    let cases: &[V] = &[
        ("set null, rows", &[NULLS, PV0], UNEW, &[LINK], &["n115_c"], &["n115_c", "n115_p"]),
        ("set null, whole table", &[NULLS, PV0], "UPDATE n115_p SET v=9", &[UNEW, LINK], &["n115_c"], &["n115_c", "n115_p"]),
        ("set null, nothing on delete", &["CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE SET NULL)", PV0], UNEW, &[LINK], &["n115_c"], &["n115_c", "n115_p"]),
        // (MySQL's InnoDB has no SET DEFAULT.)
        ("set default [nomysql]", &["CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9) DEFAULT 'ua', FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE SET DEFAULT)", PV0], UNEW, &["INSERT INTO n115_c VALUES(8,'ua')", LINK], &["n115_c"], &["n115_c", "n115_p"]),
        ("one level further", &[CASC, "CREATE TABLE n115_g(id int PRIMARY KEY, cp varchar(9), FOREIGN KEY(cp) REFERENCES n115_c(p) ON UPDATE SET NULL)", PV0], UNEW, &[LINK, "INSERT INTO n115_g VALUES(99,'new')"], &["n115_c", "n115_g"], &["n115_c", "n115_g", "n115_p"]),
        ("follows", &[CASC, PV0], UNEW, &[LINK], &["n115_c"], &["n115_c", "n115_p"]),
        ("follows into NULL", &[CASC, "INSERT INTO n115_p VALUES(1,'ua',1),(2,NULL,3)"], UNEW, &[LINK], &["n115_c"], &["n115_c", "n115_p"]),
        // Keys on other tables and no key at all: as before.
        ("key to the primary key", &["CREATE TABLE n115_c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES n115_p(id) ON UPDATE SET NULL ON DELETE CASCADE)", PV0], UNEW, &["INSERT INTO n115_c VALUES(9,2)"], &[], &["n115_p"]),
        ("no foreign key", &["CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9))", PV0], UNEW, &[LINK], &[], &["n115_p"]),
    ];
    for kind in KINDS {
        own_db(kind, "old_values_put_back_clear_foreign_keys", async |env, id, _| {
            for (name, setup, change, since, cleared, saved) in cases {
                if name.contains("[nomysql]") && kind == DbKind::Mysql {
                    continue;
                }
                let what = format!("{kind:?} | {name}");
                let tab = env.tab(id).await;
                tab.ok(PV).await;
                for s in *setup {
                    tab.ok(s).await;
                }
                tab.run_backup(change, Choice::Auto).await.unwrap();
                let e = env.last(id);
                for s in *since {
                    tab.ok(s).await;
                }
                let now = dump(&tab, kind).await;
                let tail = |v: &[String]| v.iter().map(|s| s.rsplit('.').next().unwrap().to_owned()).collect::<Vec<_>>();
                for delete_new_rows in [false, true] {
                    let what = format!("{what}, delete {delete_new_rows}");
                    let (p, r) = restore(env, &Request { delete_new_rows, ..env.request(id, &e) }).await;
                    assert_eq!((p.refused.as_deref(), tail(&p.tables[0].cascade_cleared)), (None, cleared.iter().map(|s| s.to_string()).collect()), "{what}");
                    let o = r.unwrap_or_else(|x| panic!("{what}: {}", told(&x)));
                    let after = dump(&tab, kind).await;
                    // (Not vacuous: the values are gone now.)
                    for t in *cleared {
                        assert_ne!(of(&after, t), of(&now, t), "{what}: {t}");
                        // (A value that only follows is still there: the result has nothing to say.)
                        let nulls = |d: &Dump| of(d, t).iter().flatten().filter(|v| *v == "∅").count();
                        assert!(tail(&o.linked).contains(&t.to_string()) || nulls(&after) == nulls(&now) && !name.contains("default"), "{what}: {:?}", o.linked);
                    }
                    if cleared.is_empty() {
                        assert!(o.linked.is_empty(), "{what}: {:?}", o.linked);
                    }
                    let b = entry(env, id, o.before_id.as_deref().unwrap());
                    let mut names: Vec<_> = b.tables.iter().map(|t| t.name.as_str()).collect();
                    names.sort();
                    assert_eq!(&names, saved, "{what}");
                    undo(env, id, &b.id).await.1.unwrap_or_else(|x| panic!("{what}: undo: {}", told(&x)));
                    let undone = dump(&tab, kind).await;
                    assert_eq!(undone, now, "{what}: undone: {}", diff(&now, &undone));
                }
                drop_all(&tab, kind).await;
            }
        })
        .await;
    }
}

/// The same where the table can't be backed up whole: refused whatever happens to the new
/// rows, also when its key would just follow.
#[tokio::test(flavor = "multi_thread")]
async fn refused_when_a_cleared_table_cannot_be_backed_up() {
    async fn check(env: &Env, id: &str, all: &Tab<'_>, kind: DbKind, what: &str, table: &str) {
        let e = env.last(id);
        let now = dump(all, kind).await;
        for delete_new_rows in [false, true] {
            let (p, r) = restore(env, &Request { delete_new_rows, ..env.request(id, &e) }).await;
            let x = r.expect_err(what);
            println!("{what}: {x}");
            assert_eq!(x.code.as_deref(), Some("BACKUP_LINKED_NOT_SAVED"), "{what}");
            // (Missing rights too, since 1.15.1.)
            assert_eq!(Some(&x.message), p.refused.as_ref(), "{what}");
            assert!(x.message.contains(table) && x.message.contains("恢复成新表") && !x.message.contains("“保留”"), "{what}: {x}");
            assert_eq!(dump(all, kind).await, now, "{what}: changed");
            assert_eq!(env.last(id).id, e.id, "{what}: a backup of a restore that didn't happen");
        }
    }
    own_db(DbKind::Mysql, "refused, cleared (another database)", async |env, id, db| {
        let tab = env.tab(id).await;
        for rule in ["SET NULL", "CASCADE"] {
            tab.ok(PV).await;
            tab.ok(PV0).await;
            tab.ok(&format!("CREATE TABLE {db}_2.far(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES {db}.n115_p(u) ON UPDATE {rule})")).await;
            tab.run_backup("UPDATE n115_p SET v=9", Choice::Auto).await.unwrap();
            tab.ok(UNEW).await;
            tab.ok(&format!("INSERT INTO {db}_2.far VALUES(9,'new')")).await;
            let far = format!("SELECT * FROM {db}_2.far");
            let had = tab.rows(&far).await;
            check(env, id, &tab, DbKind::Mysql, &format!("another database, {rule}"), &format!("{db}_2.far")).await;
            assert_eq!(tab.rows(&far).await, had, "{rule}");
            tab.ok(&format!("DROP TABLE {db}_2.far")).await;
            drop_all(&tab, DbKind::Mysql).await;
        }
    })
    .await;
    own_db(DbKind::Postgres, "refused, cleared (row level security, no rights)", async |env, id, db| {
        let tab = env.tab(id).await;
        let kind = DbKind::Postgres;
        let (cfg, _) = pg_from_env().unwrap();
        tab.ok(&format!("CREATE ROLE {db}_app LOGIN PASSWORD 'n115'")).await;
        tab.ok(&format!("GRANT {db}_app TO current_user")).await;
        let app = env.add(db_client_lib::store::config::ConnectionConfig { id: String::new(), database: Some(db.into()), user: Some(format!("{db}_app")), ..cfg }, Some("n115".into())).await;
        for (child, rls) in [(NULLS, true), (NULLS, false), (CASC, true), (CASC, false)] {
            for s in [PV, child, PV0] {
                tab.ok(s).await;
            }
            tab.ok(&format!("ALTER TABLE n115_p OWNER TO {db}_app")).await;
            if rls {
                for s in ["ALTER TABLE n115_c ENABLE ROW LEVEL SECURITY", "CREATE POLICY r ON n115_c USING (id = 1)"] {
                    tab.ok(s).await;
                }
                tab.ok(&format!("GRANT ALL ON n115_c TO {db}_app")).await;
            }
            let what = format!("{} rls {rls}", if child == NULLS { "set null" } else { "cascade" });
            let t = env.tab(&app).await;
            t.run_backup("UPDATE n115_p SET v=9", Choice::Auto).await.unwrap();
            t.ok(UNEW).await;
            tab.ok(LINK).await;
            check(env, &app, &tab, kind, &what, "public.n115_c").await;
            drop_all(&tab, kind).await;
        }
        tab.ok(&format!("REASSIGN OWNED BY {db}_app TO current_user")).await;
        tab.ok(&format!("DROP OWNED BY {db}_app")).await;
    })
    .await;
}

/// Every shape of "the child follows the parent's unique value". Restored (new rows kept, and
/// gone) and undone, the whole
/// database is as it was; with rows changed in between, undoing that undo brings them back.
#[tokio::test(flavor = "multi_thread")]
async fn children_that_follow_a_value_come_back() {
    // name, where it runs (s p m), tables, change, since, between the restore and the undo
    type A = (&'static str, &'static str, &'static [&'static str], &'static str, &'static [&'static str], &'static [&'static str]);
    let cases: &[A] = &[
        ("NULL value back, link made since", "spm", &[PV, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'ua',1),(2,NULL,3)"], "UPDATE n115_p SET u='new' WHERE id=2", &["INSERT INTO n115_c VALUES(9,'new')"], &[]),
        ("NULL value back, whole table", "spm", &[PV, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'ua',1),(2,NULL,3)"], "UPDATE n115_p SET v=9", &["UPDATE n115_p SET u='new' WHERE id=2", "INSERT INTO n115_c VALUES(9,'new')"], &[]),
        ("NULL value back, grandchild follows", "spm", &[PV, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9) UNIQUE, FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE)", "CREATE TABLE n115_g(id int PRIMARY KEY, cp varchar(9), FOREIGN KEY(cp) REFERENCES n115_c(p) ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'ua',1),(2,NULL,3)"], "UPDATE n115_p SET u='new' WHERE id=2", &["INSERT INTO n115_c VALUES(9,'new')", "INSERT INTO n115_g VALUES(99,'new')"], &[]),
        ("composite, one column goes back to NULL", "spm", &["CREATE TABLE n115_p(id int PRIMARY KEY, a int, b int, UNIQUE(a,b))", "CREATE TABLE n115_c(id int PRIMARY KEY, a int, b int, FOREIGN KEY(a,b) REFERENCES n115_p(a,b) ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,1,1),(2,2,NULL)"], "UPDATE n115_p SET b=5 WHERE id=2", &["INSERT INTO n115_c VALUES(9,2,5)", "INSERT INTO n115_c VALUES(8,2,NULL)"], &[]),
        ("composite, one column changes", "spm", &["CREATE TABLE n115_p(id int PRIMARY KEY, a int, b int, UNIQUE(a,b))", "CREATE TABLE n115_c(id int PRIMARY KEY, a int, b int, FOREIGN KEY(a,b) REFERENCES n115_p(a,b) ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,1,1),(2,2,2)"], "UPDATE n115_p SET b=5 WHERE id=2", &["INSERT INTO n115_c VALUES(9,2,5)", "INSERT INTO n115_c VALUES(8,2,NULL)", "INSERT INTO n115_c VALUES(7,7,NULL)"], &[]),
        ("swap", "spm", &[PV, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'x',1),(2,'y',3)"], "UPDATE n115_p SET v=9", &["UPDATE n115_p SET u='t' WHERE id=1", "UPDATE n115_p SET u='x' WHERE id=2", "UPDATE n115_p SET u='y' WHERE id=1", "INSERT INTO n115_c VALUES(9,'x'),(8,'y')"], &[]),
        ("chain up", "spm", &[PV, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'a',1),(2,'b',3),(3,'c',3)"], "UPDATE n115_p SET v=9", &["UPDATE n115_p SET u='d' WHERE id=3", "UPDATE n115_p SET u='c' WHERE id=2", "UPDATE n115_p SET u='b' WHERE id=1", "INSERT INTO n115_c VALUES(7,'b'),(8,'c'),(9,'d')"], &[]),
        ("chain down", "spm", &[PV, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'b',1),(2,'c',3),(3,'d',3)"], "UPDATE n115_p SET v=9", &["UPDATE n115_p SET u='a' WHERE id=1", "UPDATE n115_p SET u='b' WHERE id=2", "UPDATE n115_p SET u='c' WHERE id=3", "INSERT INTO n115_c VALUES(7,'a'),(8,'b'),(9,'c')"], &[]),
        ("others change parent and child before the undo", "spm", &[PV, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE CASCADE)", PV0], "UPDATE n115_p SET u='new' WHERE id=2", &["INSERT INTO n115_c VALUES(9,'new'),(8,'new')"], &["INSERT INTO n115_c VALUES(7,'uc')", "UPDATE n115_c SET p='ua' WHERE id=8", "UPDATE n115_p SET u='their' WHERE id=2"]),
        ("child differs in case (nocase)", "s", &["CREATE TABLE n115_p(id int PRIMARY KEY, u varchar(9) COLLATE NOCASE UNIQUE, v int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE CASCADE)", PV0], "UPDATE n115_p SET u='new' WHERE id=2", &["INSERT INTO n115_c VALUES(9,'NEW')"], &[]),
        ("child differs in case (ci)", "m", &[PV, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE CASCADE)", PV0], "UPDATE n115_p SET u='new' WHERE id=2", &["INSERT INTO n115_c VALUES(9,'NEW')"], &[]),
        ("child has another type", "s", &["CREATE TABLE n115_p(id int PRIMARY KEY, u int UNIQUE, v int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p text, FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,1,1),(2,2,3)"], "UPDATE n115_p SET u=7 WHERE id=2", &["INSERT INTO n115_c VALUES(9,'007')", "INSERT INTO n115_c VALUES(8,'7')"], &[]),
        ("numeric scale", "p", &["CREATE TABLE n115_p(id int PRIMARY KEY, u numeric UNIQUE, v int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p numeric, FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,1,1),(2,2,3)"], "UPDATE n115_p SET u=7.5 WHERE id=2", &["INSERT INTO n115_c VALUES(9,7.500)"], &[]),
        ("child column is narrower", "p", &["CREATE TABLE n115_p(id int PRIMARY KEY, u text UNIQUE, v int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(3), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'a',1),(2,'longvalue',3)"], "UPDATE n115_p SET u='new' WHERE id=2", &["INSERT INTO n115_c VALUES(9,'new')"], &[]),
        ("MySQL on update current_timestamp", "m", &[PV, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), ts datetime DEFAULT '2001-01-01' ON UPDATE CURRENT_TIMESTAMP, FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE)", PV0], "UPDATE n115_p SET u='new' WHERE id=2", &["INSERT INTO n115_c(id,p) VALUES(9,'new')"], &[]),
        ("two ways: follows one, cleared by the other", "spm", &[PV, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9) UNIQUE, FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE)", "CREATE TABLE n115_d(id int PRIMARY KEY, p varchar(9) UNIQUE, FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE)", "CREATE TABLE n115_g(id int PRIMARY KEY, c varchar(9), d varchar(9), FOREIGN KEY(c) REFERENCES n115_c(p) ON UPDATE CASCADE, FOREIGN KEY(d) REFERENCES n115_d(p) ON UPDATE SET NULL)", PV0], "UPDATE n115_p SET u='new' WHERE id=2", &["INSERT INTO n115_c VALUES(9,'new')", "INSERT INTO n115_d VALUES(9,'new')", "INSERT INTO n115_g VALUES(99,'new','new')"], &[]),
        ("two ways: follows one, deleted by the other", "spm", &[PV, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE CASCADE)", "CREATE TABLE n115_d(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES n115_p(id) ON DELETE CASCADE)", "CREATE TABLE n115_g(id int PRIMARY KEY, c varchar(9), d int, FOREIGN KEY(c) REFERENCES n115_p(u) ON UPDATE CASCADE, FOREIGN KEY(d) REFERENCES n115_d(id) ON DELETE CASCADE)", PV0], "UPDATE n115_p SET v=9", &["UPDATE n115_p SET u='new' WHERE id=2", "INSERT INTO n115_p VALUES(5,'five',5)", "INSERT INTO n115_c VALUES(9,'new'),(8,'five')", "INSERT INTO n115_d VALUES(9,5),(8,1)", "INSERT INTO n115_g VALUES(99,'new',9),(98,'new',8),(97,NULL,9)"], &["INSERT INTO n115_p VALUES(6,'six',5)", "INSERT INTO n115_d VALUES(6,6)", "INSERT INTO n115_g VALUES(90,'ua',6)"]),
        ("follows, then a third level is cleared, then follows", "spm", &[PV, "CREATE TABLE n115_c(id int PRIMARY KEY, p varchar(9) UNIQUE, FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE)", "CREATE TABLE n115_g(id int PRIMARY KEY, cp varchar(9) UNIQUE, FOREIGN KEY(cp) REFERENCES n115_c(p) ON UPDATE SET NULL)", "CREATE TABLE n115_h(id int PRIMARY KEY, gp varchar(9), FOREIGN KEY(gp) REFERENCES n115_g(cp) ON UPDATE CASCADE)", PV0], "UPDATE n115_p SET u='new' WHERE id=2", &["INSERT INTO n115_c VALUES(9,'new')", "INSERT INTO n115_g VALUES(99,'new')", "INSERT INTO n115_h VALUES(999,'new')"], &[]),
        ("key and unique value back, then delete", "spm", &["CREATE TABLE n115_p(id int PRIMARY KEY, u varchar(9) UNIQUE, v int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES n115_p(id) ON UPDATE CASCADE ON DELETE CASCADE)", "CREATE TABLE n115_d(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE CASCADE)", "CREATE TABLE n115_g(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE SET NULL)", PV0, "INSERT INTO n115_c VALUES(1,1),(2,2)"], "UPDATE n115_p SET id=id+50", &["UPDATE n115_p SET u='new' WHERE id=52", "INSERT INTO n115_d VALUES(9,'new')", "INSERT INTO n115_g VALUES(9,'new')", "INSERT INTO n115_p VALUES(5,'five',5)", "INSERT INTO n115_c VALUES(5,5)"], &["INSERT INTO n115_p VALUES(6,'six',5)", "INSERT INTO n115_c VALUES(6,6)", "INSERT INTO n115_d VALUES(6,'six')"]),
        ("key only changed, then unique value", "spm", &["CREATE TABLE n115_p(id int PRIMARY KEY, u varchar(9) UNIQUE, v int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES n115_p(id) ON UPDATE CASCADE ON DELETE CASCADE)", "CREATE TABLE n115_d(id int PRIMARY KEY, p varchar(9), FOREIGN KEY(p) REFERENCES n115_p(u) ON UPDATE CASCADE ON DELETE CASCADE)", PV0, "INSERT INTO n115_c VALUES(1,1),(2,2)"], "UPDATE n115_p SET id=52 WHERE id=2", &["INSERT INTO n115_d VALUES(9,'uc')", "INSERT INTO n115_p VALUES(5,'five',5)", "INSERT INTO n115_c VALUES(5,5),(6,52)"], &["INSERT INTO n115_c VALUES(7,2)"]),
        ("plain parent and child (primary key)", "spm", &[P, CH, G, P0, CH0, G0], "UPDATE n115_p SET v=9 WHERE k='c'", &["INSERT INTO n115_c VALUES(9,'c',9)"], &[]),
    ];
    for kind in KINDS {
        own_db(kind, "children_that_follow_a_value_come_back", async |env, id, _| {
            let k = match kind { DbKind::Sqlite => 's', DbKind::Postgres => 'p', _ => 'm' };
            let (mut whole, mut stopped) = (0, vec![]);
            for (name, _, setup, change, since, later) in cases.iter().filter(|c| c.1.contains(k)) {
                let tab = env.tab(id).await;
                for s in *setup {
                    tab.ok(s).await;
                }
                tab.run_backup(change, Choice::Auto).await.unwrap_or_else(|x| panic!("{kind:?} | {name}: {}", told(&x)));
                let e = env.last(id);
                for s in *since {
                    if let Err(x) = tab.run_backup(s, Choice::Skip).await {
                        println!("{kind:?} | {name}: {s}: {}", x.message);
                    }
                }
                for delete_new_rows in [false, true] {
                    let what = format!("{kind:?} | {name}, delete {delete_new_rows}");
                    let now = dump(&tab, kind).await;
                    let (_, r) = restore(env, &Request { delete_new_rows, ..env.request(id, &e) }).await;
                    let o = match r {
                        Ok(o) => o,
                        // A unique value in the way, a column too narrow: the database refuses.
                        Err(x) => {
                            assert_eq!(dump(&tab, kind).await, now, "{what}: refused ({x}) but changed");
                            stopped.push(what);
                            continue;
                        }
                    };
                    let b = o.before_id.unwrap();
                    if name.contains("plain parent") && !delete_new_rows {
                        assert_eq!(entry(env, id, &b).tables.len(), 1, "{what}: a key to the primary key: nothing more to back up");
                    }
                    for s in *later {
                        tab.ok(s).await;
                    }
                    let last = dump(&tab, kind).await;
                    let (_, u) = undo(env, id, &b).await;
                    let undone = dump(&tab, kind).await;
                    let u = match u {
                        Ok(u) => u,
                        Err(x) => {
                            assert_eq!(undone, last, "{what}: undo refused ({x}) but changed");
                            stopped.push(format!("{what}: undo"));
                            break;
                        }
                    };
                    if later.is_empty() {
                        assert_eq!(undone, now, "{what}: undone: {}", diff(&now, &undone));
                    } else {
                        undo(env, id, u.before_id.as_deref().unwrap()).await.1.unwrap_or_else(|x| panic!("{what}: undoing the undo: {}", told(&x)));
                        let again = dump(&tab, kind).await;
                        assert_eq!(again, last, "{what}: the undo undone: {}", diff(&last, &again));
                        undo(env, id, &b).await.1.unwrap();
                    }
                    whole += 1;
                }
                drop_all(&tab, kind).await;
            }
            println!("{kind:?}: {whole} undone, the database stopped {stopped:?}");
            assert!(stopped.iter().all(|s| ["swap", "chain", "narrower", "another type", "key "].iter().any(|n| s.contains(n))), "{stopped:?}");
        })
        .await;
    }
}
