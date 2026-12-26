//! Rows foreign keys take along (1.15.0; backup, restore, undo, restore again), the checks
//! behind them, and what must ask first. Cases that try to make a backup miss rows, each in
//! databases of this file's own. `N115_CASE=part of a name` runs some of them.
#![allow(clippy::all, clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::disallowed_methods)]

mod backup_common;
use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::commands::backup::{backup_plan_rows_in, backup_preview_in, backup_restore_in, backup_undo_in, backup_undo_preview_in};
use db_client_lib::commands::edit::{save_with, SaveGroup};
use db_client_lib::drivers::{DbKind, TableRef};
use db_client_lib::edit::{CellValue, Change, EditValue, SetValue};
use db_client_lib::store::config::ConnectionConfig;
use db_client_lib::value::Cell;

pub struct Case {
    name: &'static str,
    /// Tables (or `table|select list`), children first for the drop.
    tables: &'static [&'static str],
    setup: &'static [&'static str],
    /// SQL, or `grid-del t id=1`, `grid-set t id=1 col=val`.
    change: &'static str,
    /// Run between the change and the restore.
    between: &'static [&'static str],
    /// `Some`: expected to be refused with this code.
    refuse: Option<&'static str>,
}
const fn c(name: &'static str, tables: &'static [&'static str], setup: &'static [&'static str], change: &'static str) -> Case {
    Case { name, tables, setup, change, between: &[], refuse: None }
}

type Dump = Vec<(String, Vec<Vec<String>>)>;
async fn dump(tab: &Tab<'_>, tables: &[&str]) -> Dump {
    let mut out = vec![];
    for t in tables {
        let (t, cols) = t.split_once('|').unwrap_or((t, "*"));
        let mut r = tab.rows(&format!("SELECT {cols} FROM {t}")).await;
        r.sort();
        out.push((t.to_owned(), r));
    }
    out
}
fn diff(a: &Dump, b: &Dump) -> String {
    let mut s = String::new();
    for ((t, x), (_, y)) in a.iter().zip(b) {
        let lost: Vec<_> = x.iter().filter(|r| !y.contains(r)).take(4).collect();
        let more: Vec<_> = y.iter().filter(|r| !x.contains(r)).take(4).collect();
        if x != y { s.push_str(&format!(" {t}: want-missing {lost:?} extra {more:?} ({} vs {})", x.len(), y.len())); }
    }
    s
}
fn tref(kind: DbKind, db: &str, n: &str) -> TableRef {
    let (sc, n) = n.split_once('.').map(|(a, b)| (Some(a), b)).unwrap_or((None, n));
    TableRef { database: if kind == DbKind::Sqlite { "main".into() } else { db.into() }, schema: (kind == DbKind::Postgres).then(|| sc.unwrap_or("public").into()), name: n.into() }
}
fn kv(s: &str) -> Vec<CellValue> {
    s.split(',').map(|p| { let (a, b) = p.split_once('=').unwrap(); CellValue { column: a.into(), value: Cell::Text(b.replace('_', " ")) } }).collect()
}

async fn drop_all(tab: &Tab<'_>, kind: DbKind, tables: &[&str]) {
    if kind == DbKind::Mysql { tab.ok("SET foreign_key_checks = 0").await; }
    if kind == DbKind::Sqlite { tab.ok("PRAGMA foreign_keys = OFF").await; }
    for t in tables {
        let t = t.split('|').next().unwrap();
        tab.ok(&format!("DROP TABLE IF EXISTS {t}{}", if kind == DbKind::Postgres { " CASCADE" } else { "" })).await;
    }
    if kind == DbKind::Mysql { tab.ok("SET foreign_key_checks = 1").await; }
    if kind == DbKind::Sqlite { tab.ok("PRAGMA foreign_keys = ON").await; }
}

async fn run(env: &Env, id: &str, db: &str, kind: DbKind, case: &Case, fails: &mut Vec<String>) {
    let own = |s: &&str| s.replace("dbclient.", &format!("{db}.")).replace("n115_db2", &format!("{db}_2"));
    let (tables, setup): (Vec<String>, Vec<String>) = (case.tables.iter().map(own).collect(), case.setup.iter().map(own).collect());
    let tables: &[&str] = &tables.iter().map(String::as_str).collect::<Vec<_>>();
    let change = &own(&case.change);
    let tab = env.tab(id).await;
    drop_all(&tab, kind, tables).await;
    for s in &setup {
        if let Err(e) = tab.run_backup(s, Choice::Skip).await { fails.push(format!("[{kind:?}] {}: setup {s}: {e}", case.name)); drop_all(&tab, kind, tables).await; return; }
    }
    let before = dump(&tab, tables).await;
    let n = env.list(id).len();
    // (cascade table → rows announced)
    let mut said: Vec<(String, bool, Option<u64>)> = vec![];
    let mut mode = String::new();
    let mut take = |p: &db_client_lib::backup::before::Plan| {
        mode = format!("{:?}{}", p.mode, p.why.as_ref().map(|w| format!(" {w:?}")).unwrap_or_default());
        for t in &p.tables { said.push((t.name.clone(), t.cascade, t.reached.and_then(|r| Some(r.deleted? + r.updated?)))); }
    };
    let words: Vec<&str> = change.split(' ').collect();
    let r = if words[0].starts_with("grid-") {
        let key = kv(words[2]);
        let ch = if words[0] == "grid-del" { Change::Delete { key } } else {
            Change::Update { key, old: vec![], set: kv(words[3]).into_iter().map(|c| SetValue { column: c.column, value: EditValue::Text(if let Cell::Text(t) = c.value { t } else { unreachable!() }) }).collect() }
        };
        let g = SaveGroup { table: tref(kind, db, words[1]), key: None, changes: vec![ch.clone()] };
        match backup_plan_rows_in(&env.state, &tab.sid, None, std::slice::from_ref(&g)).await { Ok(p) => take(&p[0]), Err(e) => println!("   plan: {e}") }
        save_with(&env.state, &tab.sid, &tref(kind, db, words[1]), &[ch], false, None, Choice::Auto).await.map(|_| ())
    } else {
        take(&env.plan(&tab, &[change.clone()]).await[0]);
        tab.run_backup(change, Choice::Auto).await.map(|_| ())
    };
    let mut bad = |s: String| {
        if KNOWN.iter().any(|(k, n, what, _)| *k == kind && *n == case.name && s.contains(what)) {
            println!("   known: {s}");
        } else {
            println!("   FAIL {s}");
            fails.push(format!("[{kind:?}] {}: {s}", case.name));
        }
    };
    println!("[{kind:?}] {} — {mode}", case.name);
    if let Err(e) = r {
        let now = dump(&tab, tables).await;
        println!("   refused {:?} {} {}", e.code, e.message, e.data.as_ref().map(|d| d["backupPlan"]["why"].to_string()).unwrap_or_default());
        if now != before { bad(format!("refused but changed:{}", diff(&before, &now))); }
        if env.list(id).len() != n { bad("refused but a backup stays".into()); }
        if case.refuse.is_none_or(|c| e.code.as_deref() != Some(c)) { bad(format!("refused {:?} {}", e.code, e.message)); }
        drop_all(&tab, kind, tables).await;
        return;
    }
    if let Some(c) = case.refuse { bad(format!("should be refused with {c}")); }
    let changed = dump(&tab, tables).await;
    let sizes: Vec<String> = before.iter().zip(&changed).map(|((t, a), (_, b))| {
        // Rows gone or different, duplicates counted.
        let mut left = b.clone();
        let gone = a.iter().filter(|r| match left.iter().position(|x| &x == r) { Some(i) => { left.remove(i); false } None => true }).count() as u64;
        let name = t.rsplit('.').next().unwrap().trim_matches(|c| c == '"' || c == '`');
        let s = said.iter().find(|(n, _, _)| n.eq_ignore_ascii_case(name));
        match s {
            Some((_, true, Some(k))) if *k < gone => bad(format!("announced {k} rows of {t}, really {gone}")),
            None if gone > 0 => bad(format!("{t}: {gone} rows changed, table not announced")),
            _ => {}
        }
        format!("{t}:{gone}/{:?}", s.map(|s| s.2))
    }).collect();
    println!("   changed (really/said) {}", sizes.join(" "));
    if env.list(id).len() == n { if changed != before { bad("no backup made".into()); } drop_all(&tab, kind, tables).await; return; }
    let e = env.last(id);
    println!("   backup {:?}", e.tables.iter().map(|t| (t.name.clone(), t.rows, t.partial)).collect::<Vec<_>>());
    for s in case.between { tab.ok(s).await; }
    let at_restore = dump(&tab, tables).await;
    let mut req = env.request(id, &e);
    let mut stay = 0;
    // What it is after a restore: in a table of which the backup has some rows, the ones under
    // a key the change made stay whatever is chosen.
    let mut want = before.clone();
    match backup_preview_in(&env.state, &req).await {
        Ok(p) => stay = p.tables.iter().map(|t| t.keys_kept.unwrap_or(0)).sum(),
        Err(x) => bad(format!("preview: {x}")),
    }
    if (e.tables.iter().any(|t| !t.partial) || stay > 0) && case.between.is_empty() {
        // Whole tables, or a key changed together with other columns: rows under a key the change made are new ones and stay, unless they
        // are to go, the number confirmed. Then it is exact (below).
        match backup_restore_in(&env.state, &req).await {
            Ok(o) => {
                for ((t, x), y) in want.iter_mut().zip(dump(&tab, tables).await) {
                    if let Some(r) = x.iter().find(|r| !y.1.contains(r)) { bad(format!("after restore, new rows kept: {t} lacks {r:?}")); }
                    let name = t.split('|').next().unwrap().rsplit('.').next().unwrap().trim_matches(|c| c == '"' || c == '`');
                    if e.tables.iter().any(|b| b.partial && b.name.eq_ignore_ascii_case(name)) { *x = y.1; }
                }
                env.undo(id, o.before_id.as_deref().unwrap()).await;
            }
            Err(x) => {
                println!("   refused, new rows kept: {:?} {}", x.code, x.message);
                if dump(&tab, tables).await != at_restore { bad("refused restore changed something".into()); }
            }
        }
        req.delete_new_rows = true;
        let k = db_client_lib::backup::restore::rows_to_delete(&backup_preview_in(&env.state, &req).await.unwrap());
        req.confirm_rows = Some(k);
        println!("   {k} new rows to go");
    }
    match backup_restore_in(&env.state, &req).await {
        Err(x) => {
            let now = dump(&tab, tables).await;
            println!("   restore refused {:?} {} {:?}", x.code, x.message, x.detail);
            if now != at_restore { bad(format!("restore refused but changed:{}", diff(&at_restore, &now))); }
            if case.between.is_empty() { bad(format!("restore refused: {:?} {}", x.code, x.message)); }
        }
        Ok(o) => {
            let now = dump(&tab, tables).await;
            if now != want { if case.between.is_empty() { bad(format!("after restore:{}", diff(&want, &now))); } else { println!("   after restore vs original:{}", diff(&before, &now)); } }
            let b = o.before_id.clone().unwrap();
            let u = async {
                let p = backup_undo_preview_in(&env.state, id, &b, true).await?;
                let k = db_client_lib::backup::restore::rows_to_delete(&p);
                backup_undo_in(&env.state, id, &b, true, None, Some(k), false).await
            }.await;
            match u {
                Err(x) => bad(format!("undo refused: {:?} {} {:?}", x.code, x.message, x.detail)),
                Ok(_) => {
                    let now2 = dump(&tab, tables).await;
                    if now2 != at_restore { bad(format!("after undo:{}", diff(&at_restore, &now2))); }
                    match backup_restore_in(&env.state, &req).await {
                        Err(x) => bad(format!("second restore: {:?} {}", x.code, x.message)),
                        Ok(_) => { let n3 = dump(&tab, tables).await; if n3 != now { bad(format!("second restore:{}", diff(&now, &n3))); } }
                    }
                }
            }
        }
    }
    drop_all(&tab, kind, tables).await;
}

/// What isn't exact and why that is accepted: (database, case, part of the message, reason).
const KNOWN: &[(DbKind, &str, &str, &str)] = &[
    (DbKind::Sqlite, "fk off", "c: want-missing", "the tab switched foreign keys off; the undo's own connection has them on, and its preview says the child goes too"),
    (DbKind::Postgres, "key from a function", "extra [[\"101\", \"a\"]]", "a new key from a function isn't worked out again: the row stays as a new one, like 1.14.0"),
    (DbKind::Postgres, "ci case change", "extra [[\"AB\", \"a\"]]", "the same, and the collation says both keys are equal"),
    (DbKind::Postgres, "other schema same name", "announced", "both tables are announced; this harness looks them up by name only"),
    (DbKind::Postgres, "inherited grid", "not announced", "announced as the table the save names"),
    (DbKind::Postgres, "partition named directly", "not announced", "announced as the partition named"),
    (DbKind::Mysql, "backtick names", "not announced", "this harness doesn't unquote"),
    (DbKind::Mysql, "checks off", "RESTORE_NOT_COMPLETE", "the tab switched foreign keys off: the child has no parent, so going back to that is refused and nothing changes"),
    (DbKind::Mysql, "circle not null", "1452", "MySQL checks each row as it goes in: two new rows that need each other can't be added back in place; as new tables they can"),
];

const SQLITE: &[Case] = &[
    c("rowid in SET", &["c", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON UPDATE CASCADE ON DELETE CASCADE)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1),(11,1),(12,2)"], "UPDATE p SET rowid = 100 WHERE id = 1"),
    c("_rowid_ set null", &["c", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p ON UPDATE SET NULL)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1),(11,1),(12,2)"], "UPDATE p SET _rowid_ = _rowid_ + 100 WHERE id = 1"),
    c("generated parent key", &["c", "p|id,b,g"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, b INT, g INT GENERATED ALWAYS AS (b*2) STORED UNIQUE)", "CREATE TABLE c(id INTEGER PRIMARY KEY, g INT REFERENCES p(g) ON UPDATE CASCADE)", "INSERT INTO p(id,b) VALUES(1,1),(2,2)", "INSERT INTO c VALUES(10,2),(11,4)"], "UPDATE p SET b = 50 WHERE id = 1"),
    c("generated parent key set null", &["c", "p|id,b,g"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, b INT, g INT GENERATED ALWAYS AS (b*2) VIRTUAL UNIQUE)", "CREATE TABLE c(id INTEGER PRIMARY KEY, g INT REFERENCES p(g) ON UPDATE SET NULL)", "INSERT INTO p(id,b) VALUES(1,1),(2,2)", "INSERT INTO c VALUES(10,2),(11,4)"], "UPDATE p SET b = 50 WHERE id = 1"),
    c("NULL primary keys", &["c|rowid,*", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(k TEXT PRIMARY KEY, p REFERENCES p(id) ON DELETE CASCADE, v)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(NULL,1,'x'),(NULL,1,'y'),('k',1,'z'),(NULL,2,'w')"], "DELETE FROM p WHERE id = 1"),
    c("NULL keys seeds", &["p|rowid,*"], &["CREATE TABLE p(k TEXT PRIMARY KEY, v, p REFERENCES p(k) ON DELETE CASCADE)", "INSERT INTO p VALUES(NULL,'a',NULL),(NULL,'b',NULL),('r','c',NULL),('s','d','r')"], "DELETE FROM p WHERE v < 'd'"),
    c("mixed storage", &["c|id,typeof(p),quote(p)", "p|typeof(k),quote(k),v"], &["CREATE TABLE p(k PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(k) ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO p VALUES(1,'int'),('1','text'),(1.5,'real'),(x'31','blob')", "INSERT INTO c VALUES(10,1),(11,'1'),(12,1.5),(13,x'31')"], "DELETE FROM p WHERE typeof(k) = 'integer'"),
    c("mixed storage all", &["c|id,typeof(p),quote(p)", "p|typeof(k),quote(k),v"], &["CREATE TABLE p(k PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(k) ON DELETE CASCADE)", "INSERT INTO p VALUES(1,'int'),('1','text'),(1.5,'real'),(x'31','blob')", "INSERT INTO c VALUES(10,1),(11,'1'),(12,1.5),(13,x'31')"], "DELETE FROM p WHERE v <> 'zz'"),
    Case { name: "affinity differs", tables: &["c|id,typeof(p),quote(p)", "p|typeof(k),quote(k),v"], setup: &["CREATE TABLE p(k TEXT PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p INTEGER REFERENCES p(k) ON DELETE CASCADE)", "INSERT INTO p VALUES('1','a'),('01','b'),('2','c')", "INSERT INTO c VALUES(10,1),(12,2)"], change: "DELETE FROM p WHERE k = '01'", between: &[], refuse: Some("SQLITE_CONSTRAINT") },
    c("nocase parent", &["c", "p"], &["CREATE TABLE p(k TEXT COLLATE NOCASE PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p TEXT REFERENCES p(k) ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO p VALUES('Ab','a'),('cd','b')", "INSERT INTO c VALUES(10,'aB'),(11,'AB'),(12,'CD')"], "DELETE FROM p WHERE k = 'ab'"),
    c("nocase key case change", &["c", "p"], &["CREATE TABLE p(k TEXT COLLATE NOCASE PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p TEXT REFERENCES p(k) ON UPDATE CASCADE)", "INSERT INTO p VALUES('Ab','a'),('cd','b')", "INSERT INTO c VALUES(10,'aB'),(11,'AB'),(12,'CD')"], "UPDATE p SET k = 'AB' WHERE k = 'ab'"),
    c("parent name case", &["C", "P"], &["CREATE TABLE P(Id INTEGER PRIMARY KEY, v)", "CREATE TABLE C(id INTEGER PRIMARY KEY, p REFERENCES p(ID) ON DELETE CASCADE)", "INSERT INTO P VALUES(1,'a'),(2,'b')", "INSERT INTO C VALUES(10,1),(12,2)"], "DELETE FROM p WHERE ID = 1"),
    c("without rowid composite", &["g", "c", "p"], &["CREATE TABLE p(b TEXT, a INT, v, PRIMARY KEY(a,b)) WITHOUT ROWID", "CREATE TABLE c(y TEXT, x INT, n INT, PRIMARY KEY(n,x,y), FOREIGN KEY(x,y) REFERENCES p(a,b) ON DELETE CASCADE ON UPDATE CASCADE) WITHOUT ROWID", "CREATE TABLE g(id INTEGER PRIMARY KEY, n, y, x, FOREIGN KEY(n,x,y) REFERENCES c ON DELETE SET NULL ON UPDATE CASCADE)", "INSERT INTO p VALUES('k',1,'a'),('l',1,'b')", "INSERT INTO c VALUES('k',1,7),('l',1,8),('k',1,9)", "INSERT INTO g VALUES(1,7,'k',1),(2,8,'l',1),(3,NULL,'k',1)"], "DELETE FROM p WHERE b = 'k'"),
    c("without rowid composite key change", &["g", "c", "p"], &["CREATE TABLE p(b TEXT, a INT, v, PRIMARY KEY(a,b)) WITHOUT ROWID", "CREATE TABLE c(y TEXT, x INT, n INT, PRIMARY KEY(n,x,y), FOREIGN KEY(x,y) REFERENCES p(a,b) ON DELETE CASCADE ON UPDATE CASCADE) WITHOUT ROWID", "CREATE TABLE g(id INTEGER PRIMARY KEY, n, y, x, FOREIGN KEY(n,x,y) REFERENCES c ON DELETE SET NULL ON UPDATE CASCADE)", "INSERT INTO p VALUES('k',1,'a'),('l',1,'b')", "INSERT INTO c VALUES('k',1,7),('l',1,8),('k',1,9)", "INSERT INTO g VALUES(1,7,'k',1),(2,8,'l',1),(3,NULL,'k',1)"], "UPDATE p SET a = a + 1"),
    c("swap keys", &["c", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON UPDATE CASCADE)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1),(11,1),(12,2)"], "UPDATE p SET id = -id"),
    c("all plus one desc", &["c", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON UPDATE CASCADE)", "INSERT INTO p VALUES(1,'a'),(3,'b'),(5,'c')", "INSERT INTO c VALUES(10,1),(11,3),(12,5)"], "UPDATE p SET id = id + 1"),
    c("fk off", &["c", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON DELETE CASCADE)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1),(12,2)", "PRAGMA foreign_keys=OFF"], "DELETE FROM p WHERE id=1"),
    c("two paths delete and set null", &["c", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, a REFERENCES p(id) ON DELETE SET NULL, b REFERENCES p(id) ON DELETE CASCADE)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1,2),(11,1,1),(12,2,1),(13,1,NULL)"], "DELETE FROM p WHERE id=1"),
    c("insert or replace", &["c", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON DELETE CASCADE)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1),(12,2)"], "INSERT OR REPLACE INTO p VALUES(1,'new')"),
    c("upsert do update key", &["c", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON UPDATE CASCADE)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1),(12,2)"], "INSERT INTO p VALUES(1,'new') ON CONFLICT(id) DO UPDATE SET id = 77, v = 'q'"),
    c("table-level on conflict replace", &["c", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, u UNIQUE ON CONFLICT REPLACE)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON DELETE CASCADE)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1),(12,2)"], "UPDATE p SET u = 'a' WHERE id = 2"),
    c("table-level replace plain insert", &["c", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, u UNIQUE ON CONFLICT REPLACE)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON DELETE CASCADE)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1),(12,2)"], "INSERT INTO p VALUES(3,'a')"),
    c("set default", &["c", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p INT DEFAULT 2 REFERENCES p(id) ON DELETE SET DEFAULT)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1),(12,2)"], "DELETE FROM p WHERE id=1"),
    c("grid delete quoted names", &["\"c d\"", "\"p'q\""], &["CREATE TABLE \"p'q\"(\"i d\" INTEGER PRIMARY KEY, v)", "CREATE TABLE \"c d\"(id INTEGER PRIMARY KEY, \"p p\" REFERENCES \"p'q\"(\"i d\") ON DELETE CASCADE)", "INSERT INTO \"p'q\" VALUES(1,'a'),(2,'b')", "INSERT INTO \"c d\" VALUES(10,1),(12,2)"], "DELETE FROM \"p'q\" WHERE \"i d\"=1"),
    c("child not null check in circle", &["b", "a"], &["CREATE TABLE a(id INTEGER PRIMARY KEY, b INT NOT NULL REFERENCES b(id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED)", "CREATE TABLE b(id INTEGER PRIMARY KEY, a INT NOT NULL REFERENCES a(id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED)", "BEGIN", "INSERT INTO a VALUES(1,1),(2,2)", "INSERT INTO b VALUES(1,1),(2,2)", "COMMIT"], "DELETE FROM a WHERE id=1"),
    c("trigger re-fires on restore", &["l", "c", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, n INT)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON DELETE CASCADE)", "CREATE TABLE l(id INTEGER PRIMARY KEY, t)", "INSERT INTO p VALUES(1,2),(2,1)", "INSERT INTO c VALUES(10,1),(11,1),(12,2)", "CREATE TRIGGER ci AFTER INSERT ON c BEGIN UPDATE p SET n=n+1 WHERE id=NEW.p; END"], "DELETE FROM p WHERE id=1"),
    c("trigger changes surviving parent on restore", &["c", "p"], &["CREATE TABLE p(id INTEGER PRIMARY KEY, n INT)", "CREATE TABLE c(id INTEGER PRIMARY KEY, a REFERENCES p(id) ON DELETE CASCADE, b REFERENCES p(id))", "INSERT INTO p VALUES(1,2),(2,1)", "INSERT INTO c VALUES(10,1,2),(11,2,2)", "CREATE TRIGGER ci AFTER INSERT ON c BEGIN UPDATE p SET n=n+1 WHERE id=NEW.b; END"], "DELETE FROM p WHERE id=1"),
    c("text real key", &["c|id,quote(p)", "p|quote(k),v"], &["CREATE TABLE p(k REAL PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REAL REFERENCES p(k) ON DELETE CASCADE)", "INSERT INTO p VALUES(0.1,'a'),(1e300,'b'),(0.30000000000000004,'c'),(3.0,'d')", "INSERT INTO c VALUES(10,0.1),(11,1e300),(12,0.30000000000000004),(13,3)"], "DELETE FROM p"),
    c("text with quotes nul unicode", &["c|id,hex(p)", "p|hex(k),v"], &["CREATE TABLE p(k TEXT PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p TEXT REFERENCES p(k) ON DELETE CASCADE)", "INSERT INTO p VALUES('a''b','a'),('é',2),('e'||char(769),3),('x ',4),('x',5),('a'||char(0)||'b',6)", "INSERT INTO c SELECT rowid, k FROM p"], "DELETE FROM p"),
    Case { name: "new key taken by another row", tables: &["c", "p"], setup: &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1),(12,2)"], change: "UPDATE p SET id = 100 WHERE id = 1", between: &["DELETE FROM p WHERE id=100", "INSERT INTO p VALUES(100,'somebody else')", "INSERT INTO c VALUES(50,100)"], refuse: None },
    Case { name: "child put back by hand", tables: &["c", "p"], setup: &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON DELETE CASCADE ON UPDATE CASCADE, u UNIQUE)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1,'u1'),(12,2,'u2')"], change: "DELETE FROM p WHERE id = 1", between: &["INSERT INTO p VALUES(1,'a again')", "INSERT INTO c VALUES(10,1,'other')"], refuse: None },
    Case { name: "unique taken", tables: &["c", "p"], setup: &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON DELETE CASCADE ON UPDATE CASCADE, u UNIQUE)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1,'u1'),(12,2,'u2')"], change: "DELETE FROM p WHERE id = 1", between: &["INSERT INTO c VALUES(99,2,'u1')"], refuse: None },
    Case { name: "set null row changed again", tables: &["c", "p"], setup: &["CREATE TABLE p(id INTEGER PRIMARY KEY, v)", "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON DELETE SET NULL, u)", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1,'u1'),(12,2,'u2')"], change: "DELETE FROM p WHERE id = 1", between: &["UPDATE c SET p=2, u='mine' WHERE id=10"], refuse: None },
];

const PG: &[Case] = &[
    c("generated parent key", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, b int, g int GENERATED ALWAYS AS (b*2) STORED UNIQUE)", "CREATE TABLE n115_c(id int PRIMARY KEY, g int REFERENCES n115_p(g) ON UPDATE CASCADE)", "INSERT INTO n115_p(id,b) VALUES(1,1),(2,2)", "INSERT INTO n115_c VALUES(10,2),(11,4)"], "UPDATE n115_p SET b = 50 WHERE id = 1"),
    c("generated parent key grid", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, b int, g int GENERATED ALWAYS AS (b*2) STORED UNIQUE)", "CREATE TABLE n115_c(id int PRIMARY KEY, g int REFERENCES n115_p(g) ON UPDATE SET NULL)", "INSERT INTO n115_p(id,b) VALUES(1,1),(2,2)", "INSERT INTO n115_c VALUES(10,2),(11,4)"], "grid-set n115_p id=1 b=50"),
    c("composite reordered, partial null", &["n115_g", "n115_c", "n115_p"], &["CREATE TABLE n115_p(a int, b text, v text, PRIMARY KEY(b,a), UNIQUE(a,b))", "CREATE TABLE n115_c(id int PRIMARY KEY, y text, x int, FOREIGN KEY(x,y) REFERENCES n115_p(a,b) ON DELETE CASCADE ON UPDATE CASCADE)", "CREATE TABLE n115_g(id int PRIMARY KEY, y text, x int, FOREIGN KEY(x,y) REFERENCES n115_p(a,b) MATCH FULL ON DELETE SET NULL ON UPDATE SET DEFAULT)", "INSERT INTO n115_p VALUES(1,'k','a'),(2,'k','b')", "INSERT INTO n115_c VALUES(10,'k',1),(11,NULL,1),(12,'k',NULL),(13,'k',2)", "INSERT INTO n115_g VALUES(20,'k',1),(21,NULL,NULL),(22,'k',2)"], "DELETE FROM n115_p WHERE a=1"),
    c("composite key change", &["n115_g", "n115_c", "n115_p"], &["CREATE TABLE n115_p(a int, b text, v text, PRIMARY KEY(b,a), UNIQUE(a,b))", "CREATE TABLE n115_c(id int PRIMARY KEY, y text, x int, FOREIGN KEY(x,y) REFERENCES n115_p(a,b) ON DELETE CASCADE ON UPDATE CASCADE)", "CREATE TABLE n115_g(id int PRIMARY KEY, y text, x int, FOREIGN KEY(x,y) REFERENCES n115_p(a,b) MATCH FULL ON DELETE SET NULL ON UPDATE SET DEFAULT)", "INSERT INTO n115_p VALUES(1,'k','a'),(2,'k','b')", "INSERT INTO n115_c VALUES(10,'k',1),(11,NULL,1),(12,'k',NULL),(13,'k',2)", "INSERT INTO n115_g VALUES(20,'k',1),(21,NULL,NULL),(22,'k',2)"], "UPDATE n115_p SET a=a+10, b='z' WHERE a=1"),
    c("set null of one column (pg15)", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(t int, id int, PRIMARY KEY(t,id))", "CREATE TABLE n115_c(id int PRIMARY KEY, t int NOT NULL, p int, FOREIGN KEY(t,p) REFERENCES n115_p ON DELETE SET NULL (p))", "INSERT INTO n115_p VALUES(1,1),(1,2)", "INSERT INTO n115_c VALUES(10,1,1),(11,1,2)"], "DELETE FROM n115_p WHERE id=1"),
    c("fk to unique column", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, code text UNIQUE)", "CREATE TABLE n115_c(id int PRIMARY KEY, code text REFERENCES n115_p(code) ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'A'),(2,NULL),(3,'B')", "INSERT INTO n115_c VALUES(10,'A'),(11,NULL),(12,'B')"], "DELETE FROM n115_p WHERE id<3"),
    c("unique code changed", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, code text UNIQUE)", "CREATE TABLE n115_c(id int PRIMARY KEY, code text REFERENCES n115_p(code) ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'A'),(2,NULL),(3,'B')", "INSERT INTO n115_c VALUES(10,'A'),(11,NULL),(12,'B')"], "UPDATE n115_p SET (id, code) = (id, code || 'x') WHERE id<3"),
    c("two paths delete and set null", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, a int REFERENCES n115_p ON DELETE SET NULL, b int REFERENCES n115_p ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1,2),(11,1,1),(12,2,1),(13,1,NULL)"], "DELETE FROM n115_p WHERE id=1"),
    c("set null path that itself is a key", &["n115_g", "n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int UNIQUE REFERENCES n115_p ON DELETE SET NULL)", "CREATE TABLE n115_g(id int PRIMARY KEY, cp int REFERENCES n115_c(p) ON UPDATE CASCADE ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1),(2)", "INSERT INTO n115_c VALUES(10,1),(11,2)", "INSERT INTO n115_g VALUES(20,1),(21,2)"], "DELETE FROM n115_p WHERE id=1"),
    c("swap keys deferrable", &["n115_g", "n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY DEFERRABLE INITIALLY IMMEDIATE, v text)", "CREATE TABLE n115_g(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')"], "UPDATE n115_p SET id = 3 - id"),
    c("shift keys with children two levels", &["n115_g", "n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(p int REFERENCES n115_p ON UPDATE CASCADE, n int, PRIMARY KEY(p,n))", "CREATE TABLE n115_g(id int PRIMARY KEY, p int, n int, FOREIGN KEY(p,n) REFERENCES n115_c ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b'),(5,'c')", "INSERT INTO n115_c VALUES(1,1),(2,1),(5,9)", "INSERT INTO n115_g VALUES(1,1,1),(2,2,1),(3,5,9)"], "UPDATE n115_p SET id = id + 1000"),
    c("sign flip", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b'),(-5,'c')", "INSERT INTO n115_c VALUES(1,1),(2,2),(3,-5)"], "UPDATE n115_p SET id = -id"),
    c("key from a function", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(1,1),(2,2)"], "UPDATE n115_p SET id = abs(id) + 100 WHERE id = 1"),
    c("float uuid ts bytea numeric keys", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(f float8, u uuid, t timestamptz, b bytea, n numeric, PRIMARY KEY(f,u,t,b,n))", "CREATE TABLE n115_c(id int PRIMARY KEY, n numeric, b bytea, t timestamptz, u uuid, f float8, FOREIGN KEY(f,u,t,b,n) REFERENCES n115_p ON DELETE CASCADE)", "SET TIME ZONE 'Asia/Kathmandu'", "INSERT INTO n115_p VALUES(0.1,'00000000-0000-0000-0000-00000000000a','2026-01-01 00:00:00.123456+00','\\x00ff27',1.50),('NaN','00000000-0000-0000-0000-00000000000b','infinity','\\x',1e-20),('-Infinity','00000000-0000-0000-0000-00000000000c','0044-03-15 BC','\\x5c',7)", "INSERT INTO n115_c SELECT row_number() over(), n + 0.000, b, t, u, f FROM n115_p"], "DELETE FROM n115_p WHERE f = f"),
    c("float4 key", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(f float4 PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, f float8 REFERENCES n115_p ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(0.5,'a'),(16777216,'b'),(0.1,'c')", "INSERT INTO n115_c VALUES(1,0.5),(2,16777216)"], "DELETE FROM n115_p"),
    c("char n trailing", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(k char(5) PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, k char(5) REFERENCES n115_p ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES('a','a'),('b ','b')", "INSERT INTO n115_c VALUES(1,'a   '),(2,'b')"], "UPDATE n115_p SET k = 'zz' WHERE k = 'a'"),
    c("ci collation", &["n115_c", "n115_p"], &["CREATE COLLATION IF NOT EXISTS n115_ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false)", "CREATE TABLE n115_p(k text COLLATE n115_ci PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, k text COLLATE n115_ci REFERENCES n115_p ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES('Ab','a'),('cd','b')", "INSERT INTO n115_c VALUES(1,'aB'),(2,'CD'),(3,'AB')"], "DELETE FROM n115_p WHERE k = 'AB'"),
    c("ci case change", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(k text COLLATE n115_ci PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, k text COLLATE n115_ci REFERENCES n115_p ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES('Ab','a'),('cd','b')", "INSERT INTO n115_c VALUES(1,'aB'),(2,'CD'),(3,'AB')"], "UPDATE n115_p SET k = upper(k) WHERE k = 'AB'"),
    c("other schema same name", &["n115_s2.n115_c", "n115_c", "n115_p"], &["CREATE SCHEMA IF NOT EXISTS n115_s2", "CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE)", "CREATE TABLE n115_s2.n115_c(id int PRIMARY KEY, p int REFERENCES public.n115_p ON DELETE SET NULL)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(1,1),(2,2)", "INSERT INTO n115_s2.n115_c VALUES(1,1),(2,2),(3,1)"], "DELETE FROM n115_p WHERE id=1"),
    c("identity always and generated child", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE, d int GENERATED ALWAYS AS (p*2) STORED)", "INSERT INTO n115_p(v) VALUES('a'),('b')", "INSERT INTO n115_c(p) VALUES(1),(1),(2)"], "DELETE FROM n115_p WHERE id=1"),
    c("identity non-key column child", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(k text PRIMARY KEY, s int GENERATED ALWAYS AS IDENTITY, p int REFERENCES n115_p ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c(k,p) VALUES('a',1),('b',1),('c',2)"], "DELETE FROM n115_p WHERE id=1"),
    c("deferred fk not null circle", &["n115_b", "n115_a"], &["CREATE TABLE n115_a(id int PRIMARY KEY, b int NOT NULL)", "CREATE TABLE n115_b(id int PRIMARY KEY, a int NOT NULL REFERENCES n115_a ON DELETE CASCADE)", "INSERT INTO n115_a VALUES(1,1),(2,2)", "INSERT INTO n115_b VALUES(1,1),(2,2)", "ALTER TABLE n115_a ADD FOREIGN KEY(b) REFERENCES n115_b ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED"], "DELETE FROM n115_a WHERE id=1"),
    c("inherited parent rows", &["n115_c", "n115_p2", "n115_p|tableoid::regclass,*"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_p2(extra text, PRIMARY KEY(id)) INHERITS(n115_p)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE, q int REFERENCES n115_p2 ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_p2 VALUES(1,'a2','e'),(3,'c2','e')", "INSERT INTO n115_c VALUES(1,1,NULL),(2,2,NULL),(3,NULL,1),(4,NULL,3)"], "DELETE FROM n115_p WHERE id=1"),
    c("inherited grid", &["n115_c", "n115_p2", "n115_p|tableoid::regclass,*"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_p2(extra text, PRIMARY KEY(id)) INHERITS(n115_p)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE, q int REFERENCES n115_p2 ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_p2 VALUES(3,'c2','e')", "INSERT INTO n115_c VALUES(1,1,NULL),(2,2,NULL),(4,NULL,3)"], "grid-del n115_p id=3"),
    c("partitioned key move", &["n115_c", "n115_p|tableoid::regclass,*"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text) PARTITION BY RANGE(id)", "CREATE TABLE n115_p_1 PARTITION OF n115_p FOR VALUES FROM (0) TO (100)", "CREATE TABLE n115_p_2 PARTITION OF n115_p FOR VALUES FROM (100) TO (200)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(1,1),(2,2)"], "UPDATE n115_p SET id=150 WHERE id=1"),
    c("partition named directly", &["n115_c", "n115_p|tableoid::regclass,*"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text) PARTITION BY RANGE(id)", "CREATE TABLE n115_p_1 PARTITION OF n115_p FOR VALUES FROM (0) TO (100)", "CREATE TABLE n115_p_2 PARTITION OF n115_p FOR VALUES FROM (100) TO (200)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(1,1),(2,2)"], "DELETE FROM n115_p_1 WHERE id=1"),
    c("partitioned key move in grid", &["n115_c", "n115_p|tableoid::regclass,*"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text) PARTITION BY RANGE(id)", "CREATE TABLE n115_p_1 PARTITION OF n115_p FOR VALUES FROM (0) TO (100)", "CREATE TABLE n115_p_2 PARTITION OF n115_p FOR VALUES FROM (100) TO (200)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(1,1),(2,2)"], "grid-set n115_p id=1 id=150"),
    c("partitioned plain grid key move", &["n115_p|tableoid::regclass,*"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text) PARTITION BY RANGE(id)", "CREATE TABLE n115_p_1 PARTITION OF n115_p FOR VALUES FROM (0) TO (100)", "CREATE TABLE n115_p_2 PARTITION OF n115_p FOR VALUES FROM (100) TO (200)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')"], "grid-set n115_p id=1 v=zz"),
    c("child trigger on delete/insert", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, n int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE, o int REFERENCES n115_p)", "INSERT INTO n115_p VALUES(1,0),(2,5)", "INSERT INTO n115_c VALUES(1,1,2),(2,2,2)", "CREATE OR REPLACE FUNCTION n115_f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN UPDATE n115_p SET n=n+1 WHERE id=NEW.o; RETURN NEW; END $$", "CREATE TRIGGER n115_t AFTER INSERT ON n115_c FOR EACH ROW EXECUTE FUNCTION n115_f()"], "DELETE FROM n115_p WHERE id=1"),
    c("merge delete", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, n int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,0),(2,5)", "INSERT INTO n115_c VALUES(1,1),(2,2)"], "MERGE INTO n115_p t USING (VALUES(1)) s(i) ON t.id=s.i WHEN MATCHED THEN DELETE"),
    c("cte delete", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, n int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,0),(2,5)", "INSERT INTO n115_c VALUES(1,1),(2,2)"], "WITH d AS (DELETE FROM n115_p WHERE id=1 RETURNING id) SELECT * FROM d"),
    c("delete using", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, n int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,0),(2,5)", "INSERT INTO n115_c VALUES(1,1),(2,2)"], "DELETE FROM n115_p USING n115_c WHERE n115_c.p=n115_p.id AND n115_c.id=1"),
    c("update from key", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, n int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,0),(2,5)", "INSERT INTO n115_c VALUES(1,1),(2,2)"], "UPDATE n115_p SET id = x.k FROM (VALUES(1,50)) x(i,k) WHERE n115_p.id=x.i"),
    c("on conflict do update key", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, n int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,0),(2,5)", "INSERT INTO n115_c VALUES(1,1),(2,2)"], "INSERT INTO n115_p VALUES(1,9) ON CONFLICT(id) DO UPDATE SET id=70, n=EXCLUDED.n"),
    c("domain enum array keys", &["n115_c", "n115_p"], &["DROP DOMAIN IF EXISTS n115_d CASCADE", "CREATE DOMAIN n115_d AS text CHECK(VALUE<>'')", "CREATE TABLE n115_p(k n115_d, a int[], PRIMARY KEY(k,a))", "CREATE TABLE n115_c(id int PRIMARY KEY, k n115_d, a int[], FOREIGN KEY(k,a) REFERENCES n115_p ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES('x','{1,2}'),('x','{}')", "INSERT INTO n115_c VALUES(1,'x','{1,2}'),(2,'x','{}')"], "UPDATE n115_p SET k='y' WHERE a='{}'"),
    c("char type parent bigger than int", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id bigint PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(9223372036854775807,'x'),(1,'a')", "INSERT INTO n115_c VALUES(1,1)"], "DELETE FROM n115_p"),
    Case { name: "new key taken by another row", tables: &["n115_c", "n115_p"], setup: &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1),(12,2)"], change: "UPDATE n115_p SET id = 100 WHERE id = 1", between: &["DELETE FROM n115_p WHERE id=100", "INSERT INTO n115_p VALUES(100,'somebody else')", "INSERT INTO n115_c VALUES(50,100)"], refuse: None },
    Case { name: "old key taken", tables: &["n115_c", "n115_p"], setup: &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1),(12,2)"], change: "UPDATE n115_p SET id = 100 WHERE id = 1", between: &["INSERT INTO n115_p VALUES(1,'newcomer')", "INSERT INTO n115_c VALUES(50,1)"], refuse: None },
    Case { name: "child put back by hand", tables: &["n115_c", "n115_p"], setup: &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE, u text UNIQUE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1,'u1'),(12,2,'u2')"], change: "DELETE FROM n115_p WHERE id=1", between: &["INSERT INTO n115_p VALUES(1,'again')", "INSERT INTO n115_c VALUES(10,1,'other')"], refuse: None },
    Case { name: "unique taken", tables: &["n115_c", "n115_p"], setup: &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE, u text UNIQUE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1,'u1'),(12,2,'u2')"], change: "DELETE FROM n115_p WHERE id=1", between: &["INSERT INTO n115_c VALUES(99,2,'u1')"], refuse: None },
    Case { name: "set null row changed again", tables: &["n115_c", "n115_p"], setup: &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE SET NULL, u text)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1,'u1'),(12,2,'u2')"], change: "DELETE FROM n115_p WHERE id=1", between: &["UPDATE n115_c SET p=2,u='mine' WHERE id=10"], refuse: None },
    Case { name: "other parent gone too", tables: &["n115_c", "n115_p", "n115_o"], setup: &["CREATE TABLE n115_o(id int PRIMARY KEY)", "CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int REFERENCES n115_p ON DELETE CASCADE, o int REFERENCES n115_o)", "INSERT INTO n115_o VALUES(5)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1,5)"], change: "DELETE FROM n115_p WHERE id=1", between: &["DELETE FROM n115_o"], refuse: None },
];

const MYSQL: &[Case] = &[
    c("generated stored parent key", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, b int, g int GENERATED ALWAYS AS (b*2) STORED, UNIQUE KEY(g))", "CREATE TABLE n115_c(id int PRIMARY KEY, g int, FOREIGN KEY(g) REFERENCES n115_p(g) ON UPDATE CASCADE ON DELETE CASCADE)", "INSERT INTO n115_p(id,b) VALUES(1,1),(2,2)", "INSERT INTO n115_c VALUES(10,2),(11,4)"], "UPDATE n115_p SET b = 50 WHERE id = 1"),
    c("generated stored parent key grid", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, b int, g int GENERATED ALWAYS AS (b*2) STORED, UNIQUE KEY(g))", "CREATE TABLE n115_c(id int PRIMARY KEY, g int, FOREIGN KEY(g) REFERENCES n115_p(g) ON UPDATE SET NULL)", "INSERT INTO n115_p(id,b) VALUES(1,1),(2,2)", "INSERT INTO n115_c VALUES(10,2),(11,4)"], "grid-set n115_p id=1 b=50"),
    c("ci collation trailing space", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(k varchar(20) COLLATE utf8mb4_general_ci PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, k varchar(20) COLLATE utf8mb4_general_ci, FOREIGN KEY(k) REFERENCES n115_p(k) ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES('Ab ','a'),('cd','b')", "INSERT INTO n115_c VALUES(1,'aB'),(2,'CD  '),(3,'AB   ')"], "DELETE FROM n115_p WHERE k='ab'"),
    c("ci case change", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(k varchar(20) COLLATE utf8mb4_0900_ai_ci PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, k varchar(20) COLLATE utf8mb4_0900_ai_ci, FOREIGN KEY(k) REFERENCES n115_p(k) ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES('Ab','a'),('cd','b')", "INSERT INTO n115_c VALUES(1,'aB'),(2,'CD'),(3,'AB')"], "UPDATE n115_p SET k='AB' WHERE k='ab'"),
    c("unsigned bigint", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id bigint unsigned PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p bigint unsigned, FOREIGN KEY(p) REFERENCES n115_p(id) ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(18446744073709551615,'a'),(9223372036854775808,'b')", "INSERT INTO n115_c VALUES(1,18446744073709551615),(2,9223372036854775808)"], "DELETE FROM n115_p WHERE id=18446744073709551615"),
    c("unsigned bigint key change", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id bigint unsigned PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p bigint unsigned, FOREIGN KEY(p) REFERENCES n115_p(id) ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(18446744073709551615,'a'),(9223372036854775808,'b')", "INSERT INTO n115_c VALUES(1,18446744073709551615),(2,9223372036854775808)"], "UPDATE n115_p SET id=id-1 WHERE id=18446744073709551615"),
    c("binary uuid ts float keys", &["n115_c", "n115_p"], &["SET time_zone='+05:30'", "CREATE TABLE n115_p(u binary(16), t timestamp(6), f double, PRIMARY KEY(u,t,f))", "CREATE TABLE n115_c(id int PRIMARY KEY, f double, t timestamp(6) NULL, u binary(16), FOREIGN KEY(u,t,f) REFERENCES n115_p(u,t,f) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(UNHEX('00FF27005C000000000000000000000A'),'2026-01-01 01:02:03.456789',0.1),(UNHEX('0000000000000000000000000000000B'),'2026-01-01 01:02:03.456789',1e300)", "INSERT INTO n115_c SELECT ROW_NUMBER() OVER(), f, t, u FROM n115_p"], "DELETE FROM n115_p WHERE t < '2026-01-01 02:00:00'"),
    c("tz: ts in key, no fk", &["n115_p"], &["SET time_zone='+10:00'", "CREATE TABLE n115_p(dev int, t timestamp, v int, PRIMARY KEY(dev,t))", "INSERT INTO n115_p VALUES(1,'2026-01-01 01:00:00',1),(1,'2026-01-02 01:00:00',2),(2,'2026-01-02 01:00:00',3)"], "DELETE FROM n115_p WHERE dev=1"),
    c("tz: ts in key, no fk, update", &["n115_p"], &["SET time_zone='+10:00'", "CREATE TABLE n115_p(dev int, t timestamp, v int, PRIMARY KEY(dev,t))", "INSERT INTO n115_p VALUES(1,'2026-01-01 01:00:00',1),(1,'2026-01-02 01:00:00',2),(2,'2026-01-02 01:00:00',3)"], "UPDATE n115_p SET v=9 WHERE t < '2026-01-01 12:00:00'"),
    c("tz: ts in key, grid", &["n115_p"], &["SET time_zone='+10:00'", "CREATE TABLE n115_p(id int, t timestamp, v int, PRIMARY KEY(id,t))", "INSERT INTO n115_p VALUES(1,'2026-01-01 01:00:00',1),(2,'2026-01-02 01:00:00',3)"], "grid-del n115_p id=1,t=2026-01-01_01:00:00"),
    c("tz: ts in key, fk child", &["n115_c", "n115_p"], &["SET time_zone='+10:00'", "CREATE TABLE n115_p(id int PRIMARY KEY, v int)", "CREATE TABLE n115_c(p int, t timestamp, PRIMARY KEY(p,t), FOREIGN KEY(p) REFERENCES n115_p(id) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,1),(2,2)", "INSERT INTO n115_c VALUES(1,'2026-01-01 01:00:00'),(2,'2026-01-01 01:00:00')"], "DELETE FROM n115_p WHERE id=1"),
    c("tz: float key, no fk", &["n115_p"], &["SET time_zone='+10:00'", "CREATE TABLE n115_p(f float PRIMARY KEY, v int)", "INSERT INTO n115_p VALUES(0.1,1),(0.5,2)"], "DELETE FROM n115_p WHERE v=1"),
    c("utc binary double keys", &["n115_c", "n115_p"], &["SET time_zone='+00:00'", "CREATE TABLE n115_p(u binary(16), f double, PRIMARY KEY(u,f))", "CREATE TABLE n115_c(id int PRIMARY KEY, f double, u binary(16), FOREIGN KEY(u,f) REFERENCES n115_p(u,f) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(UNHEX('00FF27005C000000000000000000000A'),0.1),(UNHEX('0000000000000000000000000000000B'),1e300),(UNHEX('0000000000000000000000000000000C'),0.30000000000000004)", "INSERT INTO n115_c SELECT ROW_NUMBER() OVER(), f, u FROM n115_p"], "DELETE FROM n115_p"),
    c("float key", &["n115_p"], &["CREATE TABLE n115_p(f float PRIMARY KEY, v text)", "INSERT INTO n115_p VALUES(0.1,'a'),(0.5,'b')"], "DELETE FROM n115_p WHERE v='a'"),
    c("float key with child", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(f float PRIMARY KEY, v text, u int UNIQUE)", "CREATE TABLE n115_c(id int PRIMARY KEY, u int, FOREIGN KEY(u) REFERENCES n115_p(u) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(0.1,'a',1),(0.5,'b',2)", "INSERT INTO n115_c VALUES(1,1),(2,2)"], "DELETE FROM n115_p WHERE v='a'"),
    c("composite reordered partial null", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(a int, b varchar(9), v text, PRIMARY KEY(b,a), UNIQUE KEY(a,b))", "CREATE TABLE n115_c(id int PRIMARY KEY, y varchar(9), x int, FOREIGN KEY(x,y) REFERENCES n115_p(a,b) ON DELETE SET NULL ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'k','a'),(2,'k','b')", "INSERT INTO n115_c VALUES(10,'k',1),(11,NULL,1),(12,'k',NULL),(13,'k',2)"], "DELETE FROM n115_p WHERE a=1"),
    c("composite key change", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(a int, b varchar(9), v text, PRIMARY KEY(b,a), UNIQUE KEY(a,b))", "CREATE TABLE n115_c(id int PRIMARY KEY, y varchar(9), x int, FOREIGN KEY(x,y) REFERENCES n115_p(a,b) ON DELETE SET NULL ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'k','a'),(2,'k','b')", "INSERT INTO n115_c VALUES(10,'k',1),(11,NULL,1),(12,'k',NULL),(13,'k',2)"], "UPDATE n115_p SET a=a+10, b='zz' WHERE a=1"),
    Case { name: "cross database", tables: &["n115_db2.n115_c", "n115_p"], setup: &["CREATE DATABASE IF NOT EXISTS n115_db2", "CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_db2.n115_c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES dbclient.n115_p(id) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_db2.n115_c VALUES(10,1),(11,2)"], change: "DELETE FROM n115_p WHERE id=1", between: &[], refuse: Some("BACKUP_DECISION") },
    Case { name: "cross database same name", tables: &["n115_db2.n115_p", "n115_p"], setup: &["CREATE DATABASE IF NOT EXISTS n115_db2", "CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_db2.n115_p(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES dbclient.n115_p(id) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_db2.n115_p VALUES(10,1),(11,2)"], change: "DELETE FROM n115_p WHERE id=1", between: &[], refuse: Some("BACKUP_DECISION") },
    Case { name: "cross database grid", tables: &["n115_db2.n115_c", "n115_p"], setup: &["CREATE DATABASE IF NOT EXISTS n115_db2", "CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_db2.n115_c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES dbclient.n115_p(id) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_db2.n115_c VALUES(10,1),(11,2)"], change: "grid-del n115_p id=1", between: &[], refuse: Some("BACKUP_DECISION") },
    c("checks off", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES n115_p(id) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1),(11,2)", "SET foreign_key_checks=0"], "DELETE FROM n115_p WHERE id=1"),
    c("generated child column on fk", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int, d int GENERATED ALWAYS AS (p*2) VIRTUAL, FOREIGN KEY(p) REFERENCES n115_p(id) ON DELETE SET NULL)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c(id,p) VALUES(10,1),(11,2)"], "DELETE FROM n115_p WHERE id=1"),
    c("two paths", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, a int, b int, FOREIGN KEY(a) REFERENCES n115_p(id) ON DELETE SET NULL, FOREIGN KEY(b) REFERENCES n115_p(id) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1,2),(11,1,1),(12,2,1),(13,1,NULL)"], "DELETE FROM n115_p WHERE id=1"),
    c("two paths two parents multi-table", &["n115_c", "n115_q", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY)", "CREATE TABLE n115_q(id int PRIMARY KEY)", "CREATE TABLE n115_c(id int PRIMARY KEY, a int, b int, FOREIGN KEY(a) REFERENCES n115_p(id) ON DELETE SET NULL, FOREIGN KEY(b) REFERENCES n115_q(id) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1),(2)", "INSERT INTO n115_q VALUES(1),(2)", "INSERT INTO n115_c VALUES(10,1,2),(11,1,1),(12,2,1),(13,1,NULL)"], "DELETE n115_p, n115_q FROM n115_p JOIN n115_q ON n115_p.id=n115_q.id WHERE n115_p.id=1"),
    c("replace into", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES n115_p(id) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1),(11,2)"], "REPLACE INTO n115_p VALUES(1,'new')"),
    c("on duplicate key update key", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES n115_p(id) ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1),(11,2)"], "INSERT INTO n115_p VALUES(1,'new') ON DUPLICATE KEY UPDATE id=70"),
    c("delete order limit", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, v int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES n115_p(id) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,3),(2,2),(3,1)", "INSERT INTO n115_c VALUES(10,1),(11,2),(12,3)"], "DELETE FROM n115_p ORDER BY v LIMIT 2"),
    c("backtick names", &["`r115 c`", "`r115``p`"], &["CREATE TABLE `r115``p`(`i d` int PRIMARY KEY, v int)", "CREATE TABLE `r115 c`(id int PRIMARY KEY, `p,p` int, FOREIGN KEY(`p,p`) REFERENCES `r115``p`(`i d`) ON DELETE CASCADE)", "INSERT INTO `r115``p` VALUES(1,3),(2,2)", "INSERT INTO `r115 c` VALUES(10,1),(11,2)"], "DELETE FROM `r115``p` WHERE `i d`=1"),
    c("child trigger fires on restore", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(id int PRIMARY KEY, n int)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int, o int, FOREIGN KEY(p) REFERENCES n115_p(id) ON DELETE CASCADE, FOREIGN KEY(o) REFERENCES n115_p(id))", "INSERT INTO n115_p VALUES(1,0),(2,5)", "INSERT INTO n115_c VALUES(10,1,2),(11,2,2)", "CREATE TRIGGER n115_t AFTER INSERT ON n115_c FOR EACH ROW UPDATE n115_p SET n=n+1 WHERE id=NEW.o"], "DELETE FROM n115_p WHERE id=1"),
    c("circle not null", &["n115_b", "n115_a"], &["CREATE TABLE n115_a(id int PRIMARY KEY, b int NOT NULL)", "CREATE TABLE n115_b(id int PRIMARY KEY, a int NOT NULL, FOREIGN KEY(a) REFERENCES n115_a(id) ON DELETE CASCADE)", "INSERT INTO n115_a VALUES(1,1),(2,2)", "INSERT INTO n115_b VALUES(1,1),(2,2)", "ALTER TABLE n115_a ADD FOREIGN KEY(b) REFERENCES n115_b(id) ON DELETE CASCADE"], "DELETE FROM n115_a WHERE id=1"),
    c("partition key prefix text", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(k varbinary(300) PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, k varbinary(300), FOREIGN KEY(k) REFERENCES n115_p(k) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES('a','a'),('a ','b'),('A','c')", "INSERT INTO n115_c VALUES(1,'a'),(2,'a '),(3,'A')"], "DELETE FROM n115_p WHERE k='a '"),
    c("utf8mb4 vs latin1 decimal", &["n115_c", "n115_p"], &["CREATE TABLE n115_p(d decimal(20,5), k varchar(10) CHARACTER SET latin1, v text, PRIMARY KEY(d,k))", "CREATE TABLE n115_c(id int PRIMARY KEY, k varchar(10) CHARACTER SET latin1, d decimal(20,5), FOREIGN KEY(d,k) REFERENCES n115_p(d,k) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1.5,'é','a'),(2,'b\\\\','b')", "INSERT INTO n115_c VALUES(1,'É',1.50000),(2,'B\\\\',2)"], "DELETE FROM n115_p WHERE d<3"),
    Case { name: "new key taken by another row", tables: &["n115_c", "n115_p"], setup: &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES n115_p(id) ON DELETE CASCADE ON UPDATE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1),(12,2)"], change: "UPDATE n115_p SET id = 100 WHERE id = 1", between: &["DELETE FROM n115_p WHERE id=100", "INSERT INTO n115_p VALUES(100,'somebody else')", "INSERT INTO n115_c VALUES(50,100)"], refuse: None },
    Case { name: "unique taken", tables: &["n115_c", "n115_p"], setup: &["CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int, u varchar(9) UNIQUE, FOREIGN KEY(p) REFERENCES n115_p(id) ON DELETE CASCADE)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1,'u1'),(12,2,'u2')"], change: "DELETE FROM n115_p WHERE id=1", between: &["INSERT INTO n115_c VALUES(99,2,'u1')"], refuse: None },
    Case { name: "other parent gone too", tables: &["n115_c", "n115_p", "n115_o"], setup: &["CREATE TABLE n115_o(id int PRIMARY KEY)", "CREATE TABLE n115_p(id int PRIMARY KEY, v text)", "CREATE TABLE n115_c(id int PRIMARY KEY, p int, o int, FOREIGN KEY(p) REFERENCES n115_p(id) ON DELETE CASCADE, FOREIGN KEY(o) REFERENCES n115_o(id))", "INSERT INTO n115_o VALUES(5)", "INSERT INTO n115_p VALUES(1,'a'),(2,'b')", "INSERT INTO n115_c VALUES(10,1,5)"], change: "DELETE FROM n115_p WHERE id=1", between: &["DELETE FROM n115_o"], refuse: None },
];

async fn all(env: &Env, id: &str, db: &str, kind: DbKind, cases: &[Case]) {
    let only = std::env::var("N115_CASE").unwrap_or_default();
    let mut fails = vec![];
    for k in cases.iter().filter(|c| c.name.contains(&only)) {
        Box::pin(run(env, id, db, kind, k, &mut fails)).await;
    }
    println!("==== {kind:?}: {} cases, {} problems", cases.len(), fails.len());
    assert!(fails.is_empty(), "{}", fails.join("\n"));
}

#[tokio::test]
async fn attack_sqlite() {
    own_db(DbKind::Sqlite, "attack_sqlite", async |env, id, db| all(env, id, db, DbKind::Sqlite, SQLITE).await).await;
}
#[tokio::test]
async fn attack_postgres() {
    own_db(DbKind::Postgres, "attack_postgres", async |env, id, db| all(env, id, db, DbKind::Postgres, PG).await).await;
}
#[tokio::test]
async fn attack_mysql() {
    own_db(DbKind::Mysql, "attack_mysql", async |env, id, db| all(env, id, db, DbKind::Mysql, MYSQL).await).await;
}

// ---------------------------------------------------------------------------------------
// The checks behind the planning
// ---------------------------------------------------------------------------------------

const KINDS: [DbKind; 3] = [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql];

/// What `total_changes()` counts, as the check after the statement relies on it.
#[tokio::test]
async fn sqlite_total_changes_counts() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let tab = env.tab(&id).await;
    let count = async |sql: &str| {
        let n = async || tab.rows("SELECT total_changes()").await[0][0].parse::<i64>().unwrap();
        let a = n().await;
        tab.ok(sql).await;
        n().await - a
    };
    for s in [
        "CREATE TABLE p(id INTEGER PRIMARY KEY, u UNIQUE)",
        "CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON DELETE CASCADE ON UPDATE CASCADE)",
        "CREATE TABLE n(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON DELETE SET NULL)",
        "CREATE TABLE b(id INTEGER PRIMARY KEY, x REFERENCES p(id) ON DELETE SET NULL, y REFERENCES p(id) ON DELETE CASCADE)",
        "CREATE TABLE l(v)",
        "INSERT INTO p VALUES (1,'a'),(2,'b'),(3,'c'),(4,'d'),(5,'e')",
        "INSERT INTO c VALUES (10,1),(11,1),(12,2),(13,3)",
        "INSERT INTO n VALUES (20,1),(21,1)",
        "INSERT INTO b VALUES (30,4,4)",
    ] {
        tab.ok(s).await;
    }
    assert_eq!(count("DELETE FROM p WHERE id = 1").await, 5, "the row, 2 cascaded, 2 set to NULL");
    assert_eq!(count("UPDATE p SET id = 20 WHERE id = 2").await, 2, "the row and its child");
    assert_eq!(count("UPDATE p SET u = u WHERE id = 20").await, 1, "nothing really changed, still counted");
    assert_eq!(count("INSERT OR REPLACE INTO p VALUES (3,'new')").await, 2, "the new row and the child of the one pushed out; the row pushed out isn't counted");
    assert_eq!(count("UPDATE OR REPLACE p SET u = 'new' WHERE id = 20").await, 1, "the same for an UPDATE that pushes a row out");
    let both = count("DELETE FROM p WHERE id = 4").await;
    assert!((2..=3).contains(&both), "a row set to NULL and deleted counts once or twice: {both}");
    tab.ok("CREATE TRIGGER t AFTER DELETE ON p BEGIN INSERT INTO l VALUES (OLD.id); END").await;
    assert_eq!(count("DELETE FROM p WHERE id = 5").await, 2, "a trigger's writes");
}

/// A connection to `kind` with a table of three rows, in this file's own database.
async fn each_kind(name: &str, body: impl AsyncFn(&Env, &str, &str, DbKind)) {
    for kind in KINDS {
        own_db(kind, name, async |env, id, db| Box::pin(body(env, id, db, kind)).await).await;
    }
}

async fn t3(tab: &Tab<'_>) {
    tab.ok("CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER)").await;
    tab.ok("INSERT INTO t VALUES (1,1),(2,1),(3,2)").await;
}

/// The second check for SQL statements: a row that turned up after the backup and is changed
/// too. Everything goes back, the backup too, and the user is asked.
#[tokio::test]
async fn more_rows_than_backed_up_sql() {
    use db_client_lib::commands::backup::before_statement;
    each_kind("more_rows_than_backed_up_sql", async |env, id, db, kind| {
        let tab = env.tab(id).await;
        t3(&tab).await;
        let (conn, info) = env.state.session_entry(&tab.sid).await.unwrap();
        let rel = conn.relational().unwrap().clone();
        let db = (kind != DbKind::Sqlite).then_some(db);
        let sql = "DELETE FROM t WHERE v = 1";
        // On its own, and inside the user's transaction (only the statement goes back).
        for open in [false, true] {
            if open {
                rel.execute("BEGIN", 0).await.unwrap();
                rel.execute("UPDATE t SET v = 7 WHERE id = 3", 0).await.unwrap();
            }
            let mut g = before_statement(&env.state, &info, &rel, db, sql, false, Choice::Auto, false, &[]).await.unwrap().unwrap();
            rel.execute("INSERT INTO t VALUES (4,1)", 0).await.unwrap();
            g.arm(&rel, sql).await.unwrap();
            let r = rel.execute(sql, 0).await;
            let e = g.finish(&env.state, &rel, r).await.unwrap_err();
            assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{kind:?} {open}: {e}");
            assert_eq!(e.data.unwrap()["backupPlan"]["why"], serde_json::json!({ "why": "moreRows", "backed": 2, "changed": 3 }), "{kind:?}");
            assert_eq!(env.list(id).len(), 0, "{kind:?}: the backup goes");
            if open {
                assert_eq!(tab.rows("SELECT id, v FROM t ORDER BY id").await, [["1", "1"], ["2", "1"], ["3", "7"], ["4", "1"]], "{kind:?}: the user's own change is still there");
                rel.execute("ROLLBACK", 0).await.unwrap();
            }
            assert_eq!(tab.rows("SELECT id, v FROM t ORDER BY id").await, [["1", "1"], ["2", "1"], ["3", "2"]], "{kind:?}");
        }
    })
    .await;
}

/// The third check: SQLite changed rows of a table nobody thought of. With a trigger on the
/// table that is expected (and said before the change).
#[tokio::test]
async fn sqlite_changes_nobody_thought_of() {
    use db_client_lib::commands::backup::before_statement;
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let tab = env.tab(&id).await;
    t3(&tab).await;
    tab.ok("CREATE TABLE other(v)").await;
    tab.ok("INSERT INTO other VALUES (1),(2)").await;
    let (conn, info) = env.state.session_entry(&tab.sid).await.unwrap();
    let rel = conn.relational().unwrap().clone();
    let sql = "DELETE FROM t WHERE id = 1";
    for trigger in [false, true] {
        if trigger {
            tab.ok("CREATE TRIGGER tr AFTER DELETE ON t BEGIN UPDATE other SET v = 0; END").await;
        }
        let mut g = before_statement(&env.state, &info, &rel, None, sql, false, Choice::Auto, false, &[]).await.unwrap().unwrap();
        g.arm(&rel, sql).await.unwrap();
        if !trigger {
            rel.execute("UPDATE other SET v = 0", 0).await.unwrap();
        }
        let r = rel.execute(sql, 0).await;
        let r = g.finish(&env.state, &rel, r).await;
        if trigger {
            r.unwrap();
            assert_eq!(tab.rows("SELECT count(*) FROM t").await, [["2"]]);
            assert_eq!(env.list(&id).len(), 1);
        } else {
            let e = r.unwrap_err();
            assert_eq!(e.data.unwrap()["backupPlan"]["why"], serde_json::json!({ "why": "moreRows", "backed": 1, "changed": 3 }));
            assert_eq!(tab.rows("SELECT v FROM other").await, [["1"], ["2"]]);
            assert_eq!(tab.rows("SELECT count(*) FROM t").await, [["3"]]);
            assert!(env.list(&id).is_empty());
        }
    }
}

/// The same two checks for saves of a table or a query result.
#[tokio::test]
async fn grid_saves_are_checked() {
    use db_client_lib::commands::backup::before_rows;
    each_kind("grid_saves_are_checked", async |env, id, db, kind| {
        let tab = env.tab(id).await;
        t3(&tab).await;
        let (conn, info) = env.state.session_entry(&tab.sid).await.unwrap();
        let rel = conn.relational().unwrap().clone();
        let t = tref(kind, db, "t");
        let meta = rel.table_meta(&t).await.unwrap();
        let del = |v: &str| Change::Delete { key: kv(v) };
        let group = SaveGroup { table: t.clone(), key: None, changes: vec![del("id=1"), del("id=9")] };
        let db = (kind != DbKind::Sqlite).then_some(db);
        rel.execute("BEGIN", 0).await.unwrap();
        let b = before_rows(&env.state, &info, &rel, db, &[(&group, &meta)], Choice::Auto).await.unwrap();
        let e = b.check(&rel, kind, 0).await.unwrap_err();
        assert_eq!(e.code.as_deref(), Some("BACKUP_FAILED"), "{kind:?}: one of two rows is in the backup");
        assert_eq!(e.data.unwrap()["causeCode"], "BACKUP_FEWER_ROWS", "{kind:?}");
        b.forget(&env.state, id);
        let group = SaveGroup { changes: vec![del("id=1")], ..group };
        let b = before_rows(&env.state, &info, &rel, db, &[(&group, &meta)], Choice::Auto).await.unwrap();
        rel.execute("DELETE FROM t WHERE id = 1", 0).await.unwrap();
        b.check(&rel, kind, 0).await.unwrap();
        if kind == DbKind::Sqlite {
            rel.execute("DELETE FROM t WHERE id = 2", 0).await.unwrap();
            let e = b.check(&rel, kind, 0).await.unwrap_err();
            assert_eq!(e.data.unwrap()["backupPlan"]["why"]["why"], "moreRows");
        }
        b.forget(&env.state, id);
        rel.execute("ROLLBACK", 0).await.unwrap();
        // A row that is gone fails the save with its own message, and leaves no backup.
        let e = save_with(&env.state, &tab.sid, &t, &[del("id=1"), del("id=9")], false, None, Choice::Auto).await.unwrap_err();
        assert!(e.code.as_deref() != Some("BACKUP_FAILED"), "{kind:?}: {e}");
        assert_eq!(env.list(id).len(), 0, "{kind:?}");
        assert_eq!(tab.rows("SELECT count(*) FROM t").await, [["3"]], "{kind:?}");
    })
    .await;
}

/// And for agents: what their transaction finds, and what it changed.
#[tokio::test]
async fn agent_writes_are_checked() {
    use db_client_lib::commands::backup::{agent_changed_more, agent_expects, before_agent};
    each_kind("agent_writes_are_checked", async |env, id, db, kind| {
        let tab = env.tab(id).await;
        t3(&tab).await;
        let cfg = env.state.store.get(id).await.unwrap();
        let (conn, _) = env.state.session_entry(&tab.sid).await.unwrap();
        let rel = conn.relational().unwrap().clone();
        let sql = "UPDATE t SET v = 5 WHERE v = 1";
        let b = before_agent(&env.state, &cfg, (kind != DbKind::Sqlite).then_some(db), sql, "n115", Choice::Auto).await.unwrap().unwrap();
        rel.execute("BEGIN", 0).await.unwrap();
        let x = agent_expects(&env.state, &*rel, kind, &b).await.unwrap().expect("all in the backup");
        let n = rel.execute(sql, 0).await.unwrap()[0].rows_affected;
        assert_eq!(n, Some(2), "{kind:?}");
        assert!(!agent_changed_more(&*rel, kind, &x, n).await.unwrap(), "{kind:?}");
        assert!(agent_changed_more(&*rel, kind, &x, Some(3)).await.unwrap(), "{kind:?}");
        if kind == DbKind::Sqlite {
            rel.execute("UPDATE t SET v = 6 WHERE id = 3", 0).await.unwrap();
            assert!(agent_changed_more(&*rel, kind, &x, n).await.unwrap());
        }
        rel.execute("ROLLBACK", 0).await.unwrap();
        tab.ok("INSERT INTO t VALUES (4,1)").await;
        assert!(agent_expects(&env.state, &*rel, kind, &b).await.unwrap().is_none(), "{kind:?}: row 4 isn't in the backup");
    })
    .await;
}

/// A row found while following foreign keys that can't be read again: no backup, rather than
/// one a row short.
#[tokio::test]
async fn a_row_gone_between_finding_and_reading() {
    use db_client_lib::backup::{before::plan_statement, before::Ctx, follow, model::{Op, Source}};
    each_kind("a_row_gone_between_finding_and_reading", async |env, id, db, kind| {
        let tab = env.tab(id).await;
        t3(&tab).await;
        tab.ok("CREATE TABLE c(id INTEGER PRIMARY KEY, t INTEGER, FOREIGN KEY (t) REFERENCES t(id) ON DELETE CASCADE)").await;
        tab.ok("INSERT INTO c VALUES (10,1),(11,1),(12,2)").await;
        let cfg = env.state.store.get(id).await.unwrap();
        let (conn, _) = env.state.session_entry(&tab.sid).await.unwrap();
        let rel = conn.relational().unwrap().clone();
        let db = (kind != DbKind::Sqlite).then_some(db);
        let plan = plan_statement(&env.state.backups, &cfg, &*rel, db, "DELETE FROM t WHERE id = 1", false, 1 << 30).await.unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let budget = follow::Budget { bytes: None, rows: None, deadline: None, cancel: &cancel };
        rel.execute("BEGIN", 0).await.unwrap();
        let found = follow::collect(&*rel, kind, plan.job.as_ref().unwrap(), true, &budget).await.unwrap();
        rel.execute("DELETE FROM c WHERE id = 11", 0).await.unwrap();
        let source = Source::BeforeChange { op: Op::Delete, targets: vec![], statement: None, client: None, task: None };
        let mut p = env.state.backups.store.begin(id).unwrap();
        p.w().unwrap().head(&db_client_lib::backup::before::head(&Ctx { cfg: &cfg, database: db, source }, db_client_lib::backup::model::Content::Rows)).unwrap();
        let e = follow::write(&*rel, kind, &found, p.w().unwrap(), &cancel, None).await.unwrap_err();
        assert_eq!(e.code.as_deref(), Some("BACKUP_FOLLOW"), "{kind:?}: {e}");
        p.discard();
        rel.execute("ROLLBACK", 0).await.unwrap();
    })
    .await;
}

/// The check after a statement can't be read (its transaction failed): an error and nothing
/// changed, never "1 row" over a COMMIT that rolls back.
#[tokio::test]
async fn pg_failed_check_is_an_error() {
    use db_client_lib::commands::backup::before_statement;
    own_db(DbKind::Postgres, "pg_failed_check_is_an_error", async |env, id, db| {
        let tab = env.tab(id).await;
        t3(&tab).await;
        let (conn, info) = env.state.session_entry(&tab.sid).await.unwrap();
        let rel = conn.relational().unwrap().clone();
        let sql = "DELETE FROM t WHERE id = 1";
        let mut g = before_statement(&env.state, &info, &rel, Some(db), sql, false, Choice::Auto, false, &[]).await.unwrap().unwrap();
        g.arm(&rel, sql).await.unwrap();
        let r = rel.execute(sql, 0).await;
        let _ = rel.execute("SELECT 1/0", 0).await;
        g.finish(&env.state, &rel, r).await.unwrap_err();
        assert_eq!(tab.rows("SELECT count(*) FROM t").await, [["3"]]);
        assert!(env.list(id).is_empty());
        // "Stop" between the backup and the statement: `arm` says so.
        let mut g = before_statement(&env.state, &info, &rel, Some(db), sql, false, Choice::Auto, false, &[]).await.unwrap().unwrap();
        rel.execute("SET LOCAL statement_timeout = 1", 0).await.unwrap();
        let _ = rel.execute("SELECT pg_sleep(1)", 0).await;
        assert!(g.arm(&rel, sql).await.is_ok(), "a failed transaction: the statement fails by itself");
        g.abandon(&env.state, &rel).await;
        assert_eq!(rel.tx_status(), db_client_lib::drivers::TxStatus::Idle);
        assert!(env.list(id).is_empty());
    })
    .await;
}

// ---------------------------------------------------------------------------------------
// Another database, hidden rows, tables without a key
// ---------------------------------------------------------------------------------------

fn why(e: &db_client_lib::error::DbError) -> serde_json::Value {
    assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{e}");
    e.data.as_ref().unwrap()["backupPlan"]["why"].clone()
}

/// MySQL and its neighbours: a statement on another database's table is backed up as
/// that database's; two databases in one statement, or through a foreign key, ask first.
#[tokio::test]
async fn mysql_other_databases() {
    own_db(DbKind::Mysql, "mysql_other_databases", async |env, id, db| {
        let tab = env.tab(id).await;
        let two = format!("{db}_2");
        t3(&tab).await;
        tab.ok(&format!("CREATE TABLE {two}.t(id INTEGER PRIMARY KEY, v INTEGER)")).await;
        tab.ok(&format!("INSERT INTO {two}.t VALUES (1,100),(2,200)")).await;
        let all = async || (tab.rows("SELECT * FROM t ORDER BY id").await, tab.rows(&format!("SELECT * FROM {two}.t ORDER BY id")).await);
        let before = all().await;
        // Directly: rows, and the whole table; from a query result.
        let save = SaveGroup { table: tref(DbKind::Mysql, &two, "t"), key: None, changes: vec![Change::Delete { key: kv("id=1") }] };
        for what in 0..3 {
            match what {
                0 => tab.run_backup(&format!("UPDATE {two}.t SET v = 0 WHERE id = 1"), Choice::Auto).await.map(|_| ()).unwrap(),
                1 => tab.run_backup(&format!("DELETE FROM {two}.t"), Choice::Auto).await.map(|_| ()).unwrap(),
                _ => db_client_lib::commands::edit::save_groups_with(&env.state, &tab.sid, std::slice::from_ref(&save), false, Some(db.into()), Choice::Auto).await.map(|_| ()).unwrap(),
            }
            assert_ne!(all().await, before, "{what}");
            let e = env.last(id);
            assert_eq!(e.database.as_deref(), Some(two.as_str()), "{what}");
            env.restore(&env.request(id, &e)).await;
            assert_eq!(all().await, before, "{what}: that database's rows are back, this one's untouched");
        }
        let n = env.list(id).len();
        let e = tab.run_backup(&format!("UPDATE t JOIN {two}.t AS o ON o.id = t.id SET t.v = 0, o.v = 0"), Choice::Auto).await.unwrap_err();
        assert_eq!(why(&e), serde_json::json!({ "why": "otherDatabase", "table": "t", "database": two, "linked": false }));
        // A child table over there.
        tab.ok(&format!("CREATE TABLE {two}.c(id INTEGER PRIMARY KEY, t INTEGER, FOREIGN KEY (t) REFERENCES {db}.t(id) ON DELETE CASCADE)")).await;
        tab.ok(&format!("INSERT INTO {two}.c VALUES (10,1)")).await;
        let linked = serde_json::json!({ "why": "otherDatabase", "table": "c", "database": two, "linked": true });
        for sql in ["DELETE FROM t WHERE id = 1", "DELETE FROM t"] {
            let e = tab.run_backup(sql, Choice::Auto).await.unwrap_err();
            assert_eq!(why(&e), linked, "{sql}");
        }
        let e = save_with(&env.state, &tab.sid, &tref(DbKind::Mysql, db, "t"), &[Change::Delete { key: kv("id=1") }], false, None, Choice::Auto).await.unwrap_err();
        assert_eq!(why(&e), linked);
        assert_eq!(env.list(id).len(), n);
        assert_eq!(all().await, before);
        // An UPDATE that doesn't touch the key reaches nothing over there.
        tab.run_backup("UPDATE t SET v = 0 WHERE id = 1", Choice::Auto).await.unwrap();
        assert_eq!(env.list(id).len(), n + 1);
        tab.ok(&format!("DROP TABLE {two}.c")).await;
    })
    .await;
}

/// Attached files and `temp` aren't backed up on their own; the tables of the main file
/// still are, with an attachment there.
#[tokio::test]
async fn sqlite_attached_and_temp() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let tab = env.tab(&id).await;
    let file = env.dir.join("att.sqlite");
    rusqlite::Connection::open(&file).unwrap().execute_batch("PRAGMA user_version = 0").unwrap();
    tab.ok(&format!("ATTACH '{}' AS x", file.display())).await;
    for s in [
        "CREATE TABLE p(id INTEGER PRIMARY KEY, v)",
        "CREATE TABLE x.p(id INTEGER PRIMARY KEY, v)",
        "CREATE TABLE x.c(id INTEGER PRIMARY KEY, p REFERENCES p(id) ON DELETE CASCADE)",
        "CREATE TABLE x.only(id INTEGER PRIMARY KEY)",
        "CREATE TEMP TABLE tp(id INTEGER PRIMARY KEY)",
        "INSERT INTO main.p VALUES (1,'main')",
        "INSERT INTO x.p VALUES (1,'att'),(2,'b')",
        "INSERT INTO x.c VALUES (10,1)",
        "INSERT INTO x.only VALUES (1)",
        "INSERT INTO tp VALUES (1)",
    ] {
        tab.ok(s).await;
    }
    for (sql, table, database) in [
        ("DELETE FROM x.p WHERE id = 1", "p", "x"),
        ("DELETE FROM X.p", "p", "x"),
        ("UPDATE x.p SET v = 0", "p", "x"),
        ("DELETE FROM temp.tp WHERE id = 1", "tp", "temp"),
        ("INSERT OR REPLACE INTO x.p VALUES (1,'new')", "p", "x"),
    ] {
        let e = tab.run_backup(sql, Choice::Auto).await.unwrap_err();
        let w = why(&e);
        assert_eq!((w["why"].as_str(), w["table"].as_str(), w["database"].as_str().map(str::to_lowercase).as_deref(), w["linked"].as_bool()), (Some("otherDatabase"), Some(table), Some(database), Some(false)), "{sql}: {w}");
    }
    let at = TableRef { database: "x".into(), schema: None, name: "p".into() };
    let e = save_with(&env.state, &tab.sid, &at, &[Change::Delete { key: kv("id=1") }], false, None, Choice::Auto).await.unwrap_err();
    assert_eq!(why(&e)["why"], "otherDatabase");
    assert!(env.list(&id).is_empty());
    assert_eq!(tab.rows("SELECT count(*) FROM x.p").await, [["2"]]);
    for sql in ["DELETE FROM p WHERE id = 1", "DELETE FROM main.p", "DELETE FROM MAIN.p WHERE id = 1"] {
        tab.run_backup(sql, Choice::Auto).await.unwrap();
        let e = env.last(&id);
        env.restore(&env.request(&id, &e)).await;
        assert_eq!(tab.rows("SELECT * FROM main.p").await, [["1", "main"]], "{sql}");
        assert_eq!(tab.rows("SELECT count(*) FROM x.p").await, [["2"]], "{sql}");
    }
}

/// Each partition is read on its own, so its own row level security counts.
#[tokio::test]
async fn pg_partition_row_security() {
    own_db(DbKind::Postgres, "pg_partition_row_security", async |env, id, db| {
        let tab = env.tab(id).await;
        let app = format!("{db}_app");
        tab.ok(&format!("CREATE ROLE {app}")).await;
        for straight in [false, true] {
            let fk = "REFERENCES p ON DELETE CASCADE";
            tab.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
            tab.ok(&format!("CREATE TABLE c(id int PRIMARY KEY, p int {}) PARTITION BY RANGE(id)", if straight { "" } else { fk })).await;
            tab.ok("CREATE TABLE c1 PARTITION OF c FOR VALUES FROM (0) TO (100)").await;
            if straight {
                tab.ok(&format!("ALTER TABLE c1 ADD FOREIGN KEY(p) {fk}")).await;
            }
            for s in ["INSERT INTO p VALUES(1,1),(2,2)", "INSERT INTO c VALUES(10,1),(11,1)", "ALTER TABLE c1 ENABLE ROW LEVEL SECURITY", "CREATE POLICY r ON c1 USING (id = 10)"] {
                tab.ok(s).await;
            }
            tab.ok(&format!("GRANT ALL ON p, c, c1 TO {app}")).await;
            tab.ok(&format!("SET ROLE {app}")).await;
            let want = serde_json::json!({ "why": "cascadeHidden", "table": "c1" });
            let e = tab.run_backup("DELETE FROM p WHERE id = 1", Choice::Auto).await.unwrap_err();
            assert_eq!(why(&e)["why"], want["why"], "{straight}");
            let e = save_with(&env.state, &tab.sid, &tref(DbKind::Postgres, db, "p"), &[Change::Delete { key: kv("id=1") }], false, None, Choice::Auto).await.unwrap_err();
            assert_eq!(why(&e)["why"], want["why"], "{straight} grid");
            // The partitioned table itself: the parent shows every row, the partition doesn't.
            if !straight {
                let e = tab.run_backup("DELETE FROM c", Choice::Auto).await.unwrap_err();
                assert_eq!(why(&e)["why"], want["why"]);
                let e = save_with(&env.state, &tab.sid, &tref(DbKind::Postgres, db, "c"), &[Change::Delete { key: kv("id=11") }], false, None, Choice::Auto).await.unwrap_err();
                assert_eq!(why(&e)["why"], want["why"]);
            }
            tab.ok("RESET ROLE").await;
            assert!(env.list(id).is_empty());
            assert_eq!(tab.rows("SELECT count(*) FROM c").await, [["2"]]);
            tab.ok("DROP TABLE c, p").await;
        }
        tab.ok(&format!("DROP OWNED BY {app}")).await;
        tab.ok(&format!("DROP ROLE {app}")).await;
    })
    .await;
}

/// A child without a key is taken whole, the others by their rows; putting it back
/// says how many rows added since go, and not without that number confirmed.
#[tokio::test]
async fn child_without_a_key_is_whole_on_its_own() {
    each_kind("child_without_a_key_is_whole_on_its_own", async |env, id, db, kind| {
        let tab = env.tab(id).await;
        t3(&tab).await;
        let fk = "FOREIGN KEY (t) REFERENCES t(id) ON DELETE CASCADE";
        tab.ok(&format!("CREATE TABLE c(id INTEGER PRIMARY KEY, t INTEGER, {fk})")).await;
        // SQLite finds a table without a primary key by its rowid, unless a column hides that.
        let hide = if kind == DbKind::Sqlite { "rowid TEXT, oid TEXT, _rowid_ TEXT, " } else { "" };
        tab.ok(&format!("CREATE TABLE line({hide}t INTEGER, v TEXT, {fk})")).await;
        tab.ok("INSERT INTO c VALUES (10,1),(12,2)").await;
        tab.ok("INSERT INTO line(t, v) VALUES (1,'a'),(1,'a'),(2,'b')").await;
        let tables = ["t", "c", "line"];
        let before = dump(&tab, &tables).await;
        for grid in [false, true] {
            let changes = vec![Change::Delete { key: kv("id=1") }];
            let plan = if grid {
                let g = SaveGroup { table: tref(kind, db, "t"), key: None, changes: changes.clone() };
                backup_plan_rows_in(&env.state, &tab.sid, None, std::slice::from_ref(&g)).await.unwrap().remove(0)
            } else {
                env.plan(&tab, &["DELETE FROM t WHERE id = 1".into()]).await.remove(0)
            };
            let said: Vec<(String, bool, Option<u64>)> = plan.tables.iter().filter(|t| t.cascade).map(|t| (t.name.clone(), t.whole, t.reached.and_then(|r| r.deleted))).collect();
            assert!(said.contains(&("c".into(), false, Some(1))) && said.contains(&("line".into(), true, Some(2))), "{kind:?} {grid}: {said:?}");
            if grid {
                save_with(&env.state, &tab.sid, &tref(kind, db, "t"), &changes, false, None, Choice::Auto).await.unwrap();
            } else {
                tab.run_backup("DELETE FROM t WHERE id = 1", Choice::Auto).await.unwrap();
            }
            let e = env.last(id);
            let mut kept: Vec<(String, u64, bool)> = e.tables.iter().map(|t| (t.name.clone(), t.rows, t.partial)).collect();
            kept.sort();
            assert_eq!(kept, [("c".into(), 1, true), ("line".into(), 3, false), ("t".into(), 1, true)], "{kind:?} {grid}");
            tab.ok("INSERT INTO line(t, v) VALUES (3,'theirs')").await;
            let now = dump(&tab, &tables).await;
            let req = env.request(id, &e);
            let p = env.preview(&req).await;
            let line = p.tables.iter().find(|t| t.name == "line").unwrap();
            assert_eq!((line.replaces_all, line.new_rows, line.counted_all, line.missing_rows), (true, Some(1), true, Some(2)), "{kind:?}");
            assert!(p.tables.iter().filter(|t| t.name != "line").all(|t| !t.replaces_all));
            for n in [None, Some(0)] {
                let r = db_client_lib::backup::restore::Request { confirm_rows: n, ..env.request(id, &e) };
                let x = backup_restore_in(&env.state, &r).await.unwrap_err();
                assert_eq!(x.code.as_deref(), Some("BACKUP_CONFIRM_ROWS"), "{kind:?} {n:?}");
                assert_eq!(dump(&tab, &tables).await, now, "{kind:?}");
            }
            // Without that table: no row goes, nothing to confirm.
            let others = p.tables.iter().filter(|t| t.name != "line").map(|t| t.id.clone()).collect();
            let o = env.restore(&db_client_lib::backup::restore::Request { tables: others, ..env.request(id, &e) }).await;
            assert!(dump(&tab, &["line"]).await[0].1.iter().any(|r| r.contains(&"theirs".to_owned())), "{kind:?}");
            env.undo(id, o.before_id.as_deref().unwrap()).await;
            let o = env.restore(&db_client_lib::backup::restore::Request { confirm_rows: Some(1), ..req }).await;
            assert_eq!(dump(&tab, &tables).await, before, "{kind:?} {grid}");
            env.undo(id, o.before_id.as_deref().unwrap()).await;
            assert_eq!(dump(&tab, &tables).await, now, "{kind:?} {grid}: undone");
            tab.ok("DELETE FROM line").await;
            for s in ["DELETE FROM t", "INSERT INTO t VALUES (1,1),(2,1),(3,2)", "INSERT INTO c VALUES (10,1),(12,2)", "INSERT INTO line(t, v) VALUES (1,'a'),(1,'a'),(2,'b')"] {
                tab.ok(s).await;
            }
        }
    })
    .await;
}

/// The change set the key and `w`, so no row under a new
/// key can be told to be the old one: all stay, and the preview says how many.
#[tokio::test]
async fn changed_keys_go_back_to_the_same_row_only() {
    each_kind("changed_keys_go_back_to_the_same_row_only", async |env, id, _, kind| {
        let tab = env.tab(id).await;
        tab.ok("CREATE TABLE t(id INTEGER PRIMARY KEY, v VARCHAR(20), w INTEGER)").await;
        tab.ok("INSERT INTO t VALUES (1,'a',1),(2,'b',2),(3,'c',3)").await;
        tab.ok("CREATE TABLE c(id INTEGER PRIMARY KEY, t INTEGER, FOREIGN KEY (t) REFERENCES t(id) ON UPDATE CASCADE)").await;
        tab.run_backup("UPDATE t SET id = id + 100, w = 0 WHERE id < 4", Choice::Auto).await.unwrap();
        let e = env.last(id);
        for s in ["DELETE FROM t WHERE id = 101", "INSERT INTO t VALUES (101,'theirs',7)", "DELETE FROM t WHERE id = 103", "UPDATE t SET w = 5 WHERE id = 102"] {
            tab.ok(s).await;
        }
        let req = env.request(id, &e);
        let p = env.preview(&req).await;
        assert_eq!((p.tables[0].keys_back, p.tables[0].keys_kept, p.tables[0].missing_rows), (Some(0), Some(2), Some(3)), "{kind:?}");
        let o = env.restore(&req).await;
        assert_eq!(tab.rows("SELECT id, v, w FROM t ORDER BY id").await, [["1", "a", "1"], ["2", "b", "2"], ["3", "c", "3"], ["101", "theirs", "7"], ["102", "b", "5"]], "{kind:?}");
        env.undo(id, o.before_id.as_deref().unwrap()).await;
        let now = [["101", "theirs", "7"], ["102", "b", "5"]];
        assert_eq!(tab.rows("SELECT id, v, w FROM t ORDER BY id").await, now, "{kind:?}");
        let mut req = req;
        req.delete_new_rows = true;
        // Only some rows are in the backup: nothing goes, whatever is asked.
        req.confirm_rows = Some(2);
        assert_eq!(backup_restore_in(&env.state, &req).await.unwrap_err().code.as_deref(), Some("BACKUP_CONFIRM_ROWS"), "{kind:?}");
        req.confirm_rows = Some(0);
        let o = env.restore(&req).await;
        assert_eq!(tab.rows("SELECT id, v, w FROM t ORDER BY id").await, [["1", "a", "1"], ["2", "b", "2"], ["3", "c", "3"], ["101", "theirs", "7"], ["102", "b", "5"]], "{kind:?}");
        env.undo(id, o.before_id.as_deref().unwrap()).await;
        assert_eq!(tab.rows("SELECT id, v, w FROM t ORDER BY id").await, now, "{kind:?}");
    })
    .await;
}

/// With the numbers: a MySQL FLOAT keeps more digits than its text shows.
#[tokio::test]
async fn mysql_float_values_are_exact() {
    own_db(DbKind::Mysql, "mysql_float_values_are_exact", async |env, id, _| {
        let tab = env.tab(id).await;
        tab.ok("CREATE TABLE f(k FLOAT PRIMARY KEY, v FLOAT, w FLOAT(7,3))").await;
        tab.ok("INSERT INTO f VALUES (0.1234567, 16777217, 1.5), (0.1, -0.1, NULL), (3e38, 1e-40, 1234.567)").await;
        let all = async || tab.rows("SELECT k + 0e0, v + 0e0, w + 0e0 FROM f ORDER BY k").await;
        let before = all().await;
        for sql in ["UPDATE f SET v = v + 0.01", "DELETE FROM f WHERE k < 1", "UPDATE f SET v = 0.123457 WHERE k > 0.11"] {
            tab.run_backup(sql, Choice::Auto).await.unwrap();
            let e = env.last(id);
            env.restore(&env.request(id, &e)).await;
            assert_eq!(all().await, before, "{sql}");
        }
    })
    .await;
}

/// Over the limit while reading: the question doesn't carry the estimate made before.
/// A grid save that is stopped says so.
#[tokio::test]
async fn over_the_limit_and_stopped() {
    each_kind("over_the_limit_and_stopped", async |env, id, db, kind| {
        env.set_limit_before(1);
        let tab = env.tab(id).await;
        t3(&tab).await;
        let text = if kind == DbKind::Mysql { "MEDIUMTEXT" } else { "TEXT" };
        tab.ok(&format!("CREATE TABLE c(id INTEGER PRIMARY KEY, t INTEGER, v {text}, FOREIGN KEY (t) REFERENCES t(id) ON DELETE CASCADE)")).await;
        for i in 0..6 {
            tab.ok(&format!("INSERT INTO c VALUES ({i}, 1, '{}')", format!("{i:04}").repeat(100_000))).await;
        }
        let t = tref(kind, db, "t");
        let del = [Change::Delete { key: kv("id=1") }];
        let e = save_with(&env.state, &tab.sid, &t, &del, false, None, Choice::Auto).await.unwrap_err();
        assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{kind:?}: {e}");
        let plan = &e.data.as_ref().unwrap()["backupPlan"];
        assert_eq!((&plan["tooBig"], &plan["overWhileReading"], &plan["totalBytes"]), (&serde_json::json!(true), &serde_json::json!(true), &serde_json::Value::Null), "{kind:?}");
        assert!(env.list(id).is_empty());
        if kind == DbKind::Sqlite {
            return;
        }
        // Another connection holds a row the backup waits for.
        let other = env.tab(id).await;
        other.ok("BEGIN").await;
        other.ok("UPDATE c SET v = '' WHERE id = 1").await;
        let stop = async {
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            db_client_lib::commands::query::cancel_in(&env.state, &tab.sid).await.unwrap();
        };
        let (r, ()) = tokio::join!(save_with(&env.state, &tab.sid, &t, &del, false, None, Choice::Auto), stop);
        let e = r.unwrap_err();
        assert_eq!(e.code.as_deref(), Some("CANCELLED"), "{kind:?}: {e}");
        other.ok("ROLLBACK").await;
        assert_eq!(tab.rows("SELECT count(*) FROM t").await, [["3"]]);
        assert!(env.list(id).is_empty());
        save_with(&env.state, &tab.sid, &t, &del, false, None, Choice::RowsOnly).await.unwrap();
    })
    .await;
}

// ---------------------------------------------------------------------------------------
// More cases
// ---------------------------------------------------------------------------------------

struct Yes;
impl db_client_lib::transfer::job::Sink for Yes {
    fn progress(&self, _: &db_client_lib::transfer::job::Progress) {}
    fn ask(&self, _: db_client_lib::transfer::job::Question, a: tokio::sync::oneshot::Sender<db_client_lib::transfer::job::Decision>) {
        let _ = a.send(db_client_lib::transfer::job::Decision::Abort);
    }
}

/// Every writer of docs/backup.md 18.3 on parent → child → grandchild, with SET NULL on the
/// side: everything comes back, and undo takes it away again.
#[tokio::test]
async fn every_writer_takes_the_linked_rows() {
    use db_client_lib::backup::{model::Op, restore::rows_to_delete, scope::{Effect, Target}};
    use db_client_lib::commands::backup::{agent_expects, before_agent, before_tables, FileHook};
    use db_client_lib::commands::{query::execute_with, result_edit::result_save_with};
    each_kind("every_writer_takes_the_linked_rows", async |env, id, db, kind| {
        let t = env.tab(id).await;
        let cfg = env.state.store.get(id).await.unwrap();
        let at = tref(kind, db, "p");
        let db = (kind != DbKind::Sqlite).then_some(db);
        let tables = ["p", "c", "g", "n"];
        for s in [
            "CREATE TABLE p(id int PRIMARY KEY, v varchar(9))",
            "CREATE TABLE c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES p(id) ON DELETE CASCADE)",
            "CREATE TABLE g(id int PRIMARY KEY, c int, FOREIGN KEY(c) REFERENCES c(id) ON DELETE CASCADE)",
            "CREATE TABLE n(id int PRIMARY KEY, c int, FOREIGN KEY(c) REFERENCES c(id) ON DELETE SET NULL)",
        ] {
            t.ok(s).await;
        }
        let del = "DELETE FROM p WHERE id=1";
        for path in ["editor", "manual commit", "begin-commit", "result save", "grid", "sql file", "agent", "import", "data sync"] {
            for s in ["DELETE FROM n", "DELETE FROM c", "DELETE FROM p", "INSERT INTO p VALUES(1,'a'),(2,'b')", "INSERT INTO c VALUES(10,1),(11,1),(12,2)", "INSERT INTO g VALUES(100,10),(101,11),(102,12)", "INSERT INTO n VALUES(200,10),(202,12)"] {
                t.ok(s).await;
            }
            let (before, n) = (dump(&t, &tables).await, env.list(id).len());
            let group = SaveGroup { table: at.clone(), key: Some(vec!["id".into()]), changes: vec![Change::Delete { key: kv("id=1") }] };
            match path {
                "editor" => drop(t.run_backup(del, Choice::Auto).await.unwrap()),
                "manual commit" => {
                    execute_with(&env.state, &t.sid, del.into(), None, None, true, None, Choice::Auto).await.unwrap();
                    t.ok("COMMIT").await;
                }
                "begin-commit" => drop(t.run_backup(&format!("BEGIN; {del}; COMMIT;"), Choice::Auto).await.unwrap()),
                "result save" => drop(result_save_with(&env.state, &t.sid, &[group], false, None, Choice::Auto).await.unwrap()),
                "grid" => drop(save_with(&env.state, &t.sid, &at, &group.changes, false, None, Choice::Auto).await.unwrap()),
                "sql file" => {
                    let f = env.dir.join("n115.sql");
                    std::fs::write(&f, format!("{del};\nUPDATE c SET p=NULL WHERE id=12;\n")).unwrap();
                    let conn = env.state.open_dedicated(id, db).await.unwrap();
                    let rel = conn.relational().unwrap().clone();
                    let job = db_client_lib::transfer::job::Job::new("n115", std::sync::Arc::new(Yes));
                    let hook = FileHook::new(&env.state, env.state.saved(&cfg.id).await.unwrap(), rel.clone(), db.map(str::to_owned), Choice::Auto, "n115.sql".into(), Some(job.clone()), true, false);
                    let req = serde_json::from_value(serde_json::json!({ "path": f.to_string_lossy() })).unwrap();
                    db_client_lib::transfer::sqlfile::run_hooked(rel, kind, &req, &job, Some(&hook)).await.unwrap();
                    let _ = conn.base().close().await;
                }
                "agent" => {
                    let b = before_agent(&env.state, &cfg, db, del, "n115", Choice::Auto).await.unwrap().unwrap();
                    let conn = env.state.open_dedicated(id, db).await.unwrap();
                    let rel = conn.relational().unwrap().clone();
                    rel.execute("BEGIN", 0).await.unwrap();
                    assert!(agent_expects(&env.state, &*rel, kind, &b).await.unwrap().is_some(), "{kind:?}");
                    rel.execute(del, 0).await.unwrap();
                    rel.execute("COMMIT", 0).await.unwrap();
                    let _ = conn.base().close().await;
                }
                _ => {
                    let op = if path == "import" { Op::Import } else { Op::DataSync };
                    before_tables(&env.state, db_client_lib::state::By::Open(&env.state.store.get(id).await.unwrap()), db, op, vec![Target { schema: None, name: "p".into(), effect: Effect::Data, inserted: false }], Choice::Auto).await.unwrap();
                    t.ok("DELETE FROM p").await;
                }
            }
            let changed = dump(&t, &tables).await;
            assert_ne!(changed, before, "{kind:?} {path}");
            assert_eq!(env.list(id).len(), n + 1, "{kind:?} {path}");
            let o = env.restore(&env.request(id, &env.last(id))).await;
            assert_eq!(diff(&before, &dump(&t, &tables).await), "", "{kind:?} {path}");
            let b = o.before_id.unwrap();
            let p = backup_undo_preview_in(&env.state, id, &b, true).await.unwrap();
            backup_undo_in(&env.state, id, &b, true, None, Some(rows_to_delete(&p)), false).await.unwrap();
            assert_eq!(diff(&changed, &dump(&t, &tables).await), "", "{kind:?} {path}: undone");
        }
    })
    .await;
}

/// One statement that changes two tables: whole tables, the linked ones of both.
#[tokio::test]
async fn one_statement_two_targets() {
    for (kind, sqls) in [
        (DbKind::Mysql, &["DELETE p, q FROM p JOIN q ON q.id=p.id WHERE p.id=1", "DELETE FROM p, q USING p JOIN q ON q.id=p.id WHERE p.id=1"][..]),
        (DbKind::Postgres, &["WITH x AS (DELETE FROM p WHERE id=1 RETURNING id) DELETE FROM q USING x WHERE q.id=x.id"][..]),
    ] {
        own_db(kind, "one_statement_two_targets", async |env, id, _| {
            let t = env.tab(id).await;
            for s in [
                "CREATE TABLE p(id int PRIMARY KEY)",
                "CREATE TABLE q(id int PRIMARY KEY)",
                "CREATE TABLE c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES p(id) ON DELETE CASCADE)",
                "CREATE TABLE d(id int PRIMARY KEY, q int, FOREIGN KEY(q) REFERENCES q(id) ON DELETE CASCADE)",
                "CREATE TABLE g(id int PRIMARY KEY, c int, FOREIGN KEY(c) REFERENCES c(id) ON DELETE CASCADE)",
                "INSERT INTO p VALUES(1),(2)",
                "INSERT INTO q VALUES(1),(2)",
                "INSERT INTO c VALUES(10,1),(12,2)",
                "INSERT INTO d VALUES(20,1),(22,2)",
                "INSERT INTO g VALUES(100,10),(102,12)",
            ] {
                t.ok(s).await;
            }
            let tables = ["p", "q", "c", "d", "g"];
            let before = dump(&t, &tables).await;
            for sql in sqls {
                t.run_backup(sql, Choice::Auto).await.unwrap();
                assert_ne!(dump(&t, &tables).await, before);
                env.restore(&env.request(id, &env.last(id))).await;
                assert_eq!(diff(&before, &dump(&t, &tables).await), "", "{sql}");
            }
            if kind == DbKind::Mysql {
                // Aliases as the targets aren't worked out: ask.
                let e = t.run_backup("DELETE a, b FROM p a JOIN q b ON a.id=b.id WHERE a.id=1", Choice::Auto).await.unwrap_err();
                assert_eq!(why(&e)["why"], "notFound");
            }
        })
        .await;
    }
}

/// "Stop" at any moment: said stopped, nothing changed and no backup stays; said done, it is
/// done. Nothing is left open.
#[tokio::test(flavor = "multi_thread")]
async fn stop_at_any_moment() {
    use db_client_lib::commands::query::{cancel_in, execute_with};
    each_kind("stop_at_any_moment", async |env, id, db, kind| {
        let t = env.tab(id).await;
        t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
        t.ok("CREATE TABLE c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES p(id) ON DELETE CASCADE)").await;
        let at = tref(kind, db, "p");
        for how in ["auto", "manual", "grid"] {
            let (mut stopped, mut ran) = (0, 0);
            for i in 0..50u64 {
                for s in ["DELETE FROM p", "INSERT INTO p VALUES(1,1),(2,2)", "INSERT INTO c VALUES(10,1),(11,1),(12,2)"] {
                    t.ok(s).await;
                }
                let n = env.list(id).len();
                let press = async {
                    tokio::time::sleep(std::time::Duration::from_micros(i * 1500)).await;
                    let _ = cancel_in(&env.state, &t.sid).await;
                };
                let run = async {
                    match how {
                        "grid" => save_with(&env.state, &t.sid, &at, &[Change::Delete { key: kv("id=1") }], false, None, Choice::Auto).await.map(|_| ()),
                        _ => execute_with(&env.state, &t.sid, "DELETE FROM p WHERE id=1".into(), None, None, how == "manual", None, Choice::Auto).await.map(|_| ()),
                    }
                };
                let (r, ()) = tokio::join!(run, press);
                // A press that came too late may still reach the next statement.
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                let mut left = t.run_backup("SELECT (SELECT count(*) FROM p), (SELECT count(*) FROM c)", Choice::Skip).await;
                if left.is_err() {
                    left = t.run_backup("SELECT (SELECT count(*) FROM p), (SELECT count(*) FROM c)", Choice::Skip).await;
                }
                left.unwrap();
                let left = t.rows("SELECT (SELECT count(*) FROM p), (SELECT count(*) FROM c)").await;
                match r {
                    Ok(()) => {
                        ran += 1;
                        assert_eq!(left, [["1", "1"]], "{kind:?} {how} {i}: said done");
                    }
                    Err(e) => {
                        stopped += 1;
                        // Stopped while backing up, or the statement itself (the database's own code).
                        assert!(matches!(e.code.as_deref(), Some("CANCELLED" | "57014" | "1317" | "1317 (70100)" | "SQLITE_INTERRUPT")), "{kind:?} {how} {i}: {:?} {e}", e.code);
                        assert_eq!(left, [["2", "3"]], "{kind:?} {how} {i}: said stopped");
                        assert_eq!(env.list(id).len(), n, "{kind:?} {how} {i}");
                        // Stopped before it ran: a transaction opened for it doesn't stay open.
                        if e.code.as_deref() == Some("CANCELLED") {
                            let tx = e.data.as_ref().and_then(|d| d.get("tx")).and_then(|t| t.get("status")).and_then(|s| s.as_str()).map(str::to_owned);
                            assert_eq!(tx.as_deref(), Some("idle"), "{kind:?} {how} {i}: left open");
                        }
                    }
                }
                let _ = t.run_backup("ROLLBACK", Choice::Skip).await;
                assert_eq!(t.run_backup("SELECT 1", Choice::Skip).await.unwrap().tx.status, db_client_lib::drivers::TxStatus::Idle);
            }
            println!("{kind:?} {how}: stopped {stopped}, ran {ran}");
            assert!(stopped > 0, "{kind:?} {how}");
        }
    })
    .await;
}

/// The transaction status and statement count an error carries.
fn tx_of(e: &db_client_lib::error::DbError) -> (String, u64) {
    let tx = e.data.as_ref().and_then(|d| d.get("tx")).cloned().unwrap_or_default();
    (tx["status"].as_str().unwrap_or_default().to_owned(), tx["statements"].as_u64().unwrap_or(0))
}

/// Manual commit with the user's own transaction open: "Stop" at any moment leaves it as it
/// was, with what they ran before still in it (the backup was made inside it, not ours to end).
/// One exception, as in [`a_late_stop_doesnt_reach_the_next_statement`]: "Stop" landing on the
/// DELETE itself on PostgreSQL fails the transaction like any failed statement of the user's.
/// Rare (more often on a busy machine, where the backup before it takes longer); counted apart
/// and kept to a quarter of the rounds.
#[tokio::test(flavor = "multi_thread")]
async fn stop_keeps_the_users_transaction() {
    use db_client_lib::commands::query::{cancel_in, execute_with};
    each_kind("stop_keeps_the_users_transaction", async |env, id, _, kind| {
        let t = env.tab(id).await;
        t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
        t.ok("CREATE TABLE c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES p(id) ON DELETE CASCADE)").await;
        let manual = |sql: &str| execute_with(&env.state, &t.sid, sql.to_owned(), None, None, true, None, Choice::Auto);
        const ROUNDS: u64 = 50;
        let (mut stopped, mut ran, mut in_the_statement) = (0, 0, 0);
        for i in 0..ROUNDS {
            for s in ["DELETE FROM p", "INSERT INTO p VALUES(1,1),(2,2)", "INSERT INTO c VALUES(10,1),(11,1),(12,2)"] {
                t.ok(s).await;
            }
            // The user's own, not committed.
            manual("INSERT INTO p VALUES(9,9)").await.unwrap();
            let press = async {
                tokio::time::sleep(std::time::Duration::from_micros(i * 1500)).await;
                let _ = cancel_in(&env.state, &t.sid).await;
            };
            let (r, ()) = tokio::join!(manual("DELETE FROM p WHERE id=1"), press);
            if let Err(e) = &r {
                if kind == DbKind::Postgres && e.code.as_deref() == Some("57014") && tx_of(e).0 == "failed" {
                    let refused = manual("SELECT 1").await.err();
                    assert_eq!(refused.and_then(|e| e.code).as_deref(), Some("25P02"), "{kind:?} {i}: the next statement");
                    t.ok("ROLLBACK").await;
                    stopped += 1;
                    in_the_statement += 1;
                    continue;
                }
            }
            let left = manual("SELECT (SELECT count(*) FROM p WHERE id = 9), (SELECT count(*) FROM p)").await.unwrap_or_else(|e| panic!("{kind:?} {i}: {e} {:?} after {:?}", e.code, r.as_ref().map(|_| ()).map_err(|e| (e.code.clone(), e.message.clone(), tx_of(e)))));
            let text = |c: &Cell| match c {
                Cell::Text(t) => t.clone(),
                other => format!("{other:?}"),
            };
            let rows = left.results[0].rows.iter().map(|r| r.iter().map(text).collect::<Vec<_>>()).collect::<Vec<_>>();
            match r {
                Ok(_) => {
                    ran += 1;
                    assert_eq!(rows, [["1", "2"]], "{kind:?} {i}: said done");
                }
                // SQLite's own rule: a DELETE interrupted inside a transaction rolls all of it
                // back. It had been sent: as before.
                Err(e) if kind == DbKind::Sqlite && e.code.as_deref() == Some("SQLITE_INTERRUPT") => {
                    stopped += 1;
                    assert_eq!(rows, [["0", "2"]], "{kind:?} {i}: {e}");
                    assert_eq!(tx_of(&e).0, "idle", "{kind:?} {i}: {e}");
                    continue;
                }
                Err(e) => {
                    stopped += 1;
                    assert_eq!(rows, [["1", "3"]], "{kind:?} {i}: said stopped: {e}");
                    let (status, n) = tx_of(&e);
                    assert_eq!(status, "active", "{kind:?} {i}: {e}");
                    assert!(n >= 1, "{kind:?} {i}: the INSERT still counts");
                }
            }
            assert_eq!(left.tx.status, db_client_lib::drivers::TxStatus::Active, "{kind:?} {i}");
            t.ok("ROLLBACK").await;
        }
        println!("{kind:?}: stopped {stopped} (in the DELETE itself, transaction failed: {in_the_statement}), ran {ran}");
        assert!(stopped > 0, "{kind:?}");
        assert!(in_the_statement <= ROUNDS / 4, "{kind:?}: stopped in the DELETE itself {in_the_statement} times in {ROUNDS}");
    })
    .await;
}

/// "Stop" right around the backup, and the next statement at once, while that cancel may still
/// be on its way: the next one always runs (not stopped, no failed transaction), and after a
/// statement that never went out nothing is left open. One exception: "Stop" landing on the
/// DELETE itself on PostgreSQL. With manual commit the transaction is the user's, and it stays
/// failed as after any failed statement, so the next one is refused (25P02); counted apart, and
/// kept to a quarter of the rounds at most so the rest is still tested.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_stop_doesnt_reach_the_next_statement() {
    use db_client_lib::commands::query::execute_with;
    each_kind("a_late_stop_doesnt_reach_the_next_statement", async |env, id, _, kind| {
        let t = env.tab(id).await;
        t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
        t.ok("CREATE TABLE c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES p(id) ON DELETE CASCADE)").await;
        const ROUNDS: u64 = 120;
        let (mut stopped, mut ran, mut in_the_statement) = (0, 0, 0);
        for i in 0..ROUNDS {
            for s in ["DELETE FROM p", "INSERT INTO p VALUES(1,1),(2,2)", "INSERT INTO c VALUES(10,1),(11,1),(12,2)"] {
                t.ok(s).await;
            }
            // "Stop" as the app sends it, saying when its cancel has started out.
            let pressed = tokio::sync::Notify::new();
            let press = async {
                tokio::time::sleep(std::time::Duration::from_micros((i % 60) * 1000)).await;
                let (conn, info) = env.state.session_entry(&t.sid).await.unwrap();
                let _ = info
                    .stop_with(async {
                        pressed.notify_one();
                        conn.cancel().await
                    })
                    .await;
            };
            // The next statement once "Stop" was pressed, its cancel perhaps still on the way.
            let run = async {
                let r = execute_with(&env.state, &t.sid, "DELETE FROM p WHERE id=1".into(), None, None, true, None, Choice::Auto).await;
                pressed.notified().await;
                let next = t.run_backup("SELECT count(*) FROM p", Choice::Skip).await;
                (r, next)
            };
            let ((r, next), ()) = tokio::join!(run, press);
            if let Err(e) = &r {
                if e.code.as_deref() == Some("57014") && tx_of(e).0 == "failed" {
                    let Err(refused) = next else { panic!("{kind:?} {i}: the next statement ran in a failed transaction") };
                    assert_eq!(refused.code.as_deref(), Some("25P02"), "{kind:?} {i}: the next statement: {refused}");
                    t.ok("ROLLBACK").await;
                    stopped += 1;
                    in_the_statement += 1;
                    continue;
                }
            }
            let next = next.unwrap_or_else(|e| panic!("{kind:?} {i}: the next statement: {e} {:?}; the statement stopped: {:?}", e.code, outcome(&r)));
            match r {
                Ok(_) => ran += 1,
                Err(e) => {
                    stopped += 1;
                    if e.code.as_deref() == Some("CANCELLED") {
                        assert_eq!(tx_of(&e).0, "idle", "{kind:?} {i}: {e}");
                        assert_eq!(next.tx.status, db_client_lib::drivers::TxStatus::Idle, "{kind:?} {i}");
                    }
                }
            }
            if next.tx.status != db_client_lib::drivers::TxStatus::Idle {
                t.ok("ROLLBACK").await;
            }
        }
        println!("{kind:?}: stopped {stopped} (in the DELETE itself, transaction failed: {in_the_statement}), ran {ran}");
        assert!(stopped > 0, "{kind:?}");
        assert!(in_the_statement <= ROUNDS / 4, "{kind:?}: stopped in the DELETE itself {in_the_statement} times in {ROUNDS}");
    })
    .await;
}

/// How a statement ended, for a failure message.
fn outcome(r: &Result<db_client_lib::commands::query::ExecuteOutcome, db_client_lib::error::DbError>) -> String {
    match r {
        Ok(o) => format!("ran, transaction {:?}", o.tx.status),
        Err(e) => format!("{e} {:?}, transaction {:?}", e.code, tx_of(e)),
    }
}

/// "Stop" pressed again and again, one right after the other, while a statement with a backup
/// runs, and the next statement as soon as it returns. A cancel can also end what DBCubby sends
/// itself to put the session back (the ROLLBACK after a count, or after a backup that failed):
/// with no transaction of the user's, the next statement always runs and nothing is left open.
/// In the user's own transaction (manual commit, a write of theirs before), it stays open with
/// that write still in it.
#[tokio::test(flavor = "multi_thread")]
async fn stops_one_after_another_leave_the_session_as_it_was() {
    use db_client_lib::commands::query::{cancel_in, execute_with};
    use std::sync::atomic::{AtomicBool, Ordering};
    each_kind("stops_one_after_another_leave_the_session_as_it_was", async |env, id, _, kind| {
        let t = env.tab(id).await;
        t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
        t.ok("CREATE TABLE c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES p(id) ON DELETE CASCADE)").await;
        let run = |sql: &str, manual: bool| execute_with(&env.state, &t.sid, sql.to_owned(), None, None, manual, None, Choice::Auto);
        let text = |c: &Cell| match c {
            Cell::Text(t) => t.clone(),
            other => format!("{other:?}"),
        };
        for own in [false, true] {
            let (mut stopped, mut ran) = (0, 0);
            let presses = std::sync::atomic::AtomicU64::new(0);
            let began = std::time::Instant::now();
            for i in 0..rounds(kind, own) {
                for s in ["DELETE FROM p", "INSERT INTO p VALUES(1,1),(2,2)", "INSERT INTO c VALUES(10,1),(11,1),(12,2)"] {
                    t.ok(s).await;
                }
                if own {
                    // The user's own, not committed.
                    run("INSERT INTO p VALUES(9,9)", true).await.unwrap();
                }
                let over = AtomicBool::new(false);
                // From a moment that moves through the backup, then without a break. (At most 50:
                // on MySQL each one that finds a query running opens a connection for its KILL.)
                let press = async {
                    tokio::time::sleep(std::time::Duration::from_micros((i % 25) * 400)).await;
                    for _ in 0..50 {
                        if over.load(Ordering::SeqCst) {
                            break;
                        }
                        let _ = cancel_in(&env.state, &t.sid).await;
                        presses.fetch_add(1, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                    }
                };
                let statement = async {
                    let r = run("DELETE FROM p WHERE id=1", own).await;
                    over.store(true, Ordering::SeqCst);
                    r
                };
                let (r, ()) = tokio::join!(statement, press);
                let next = run("SELECT (SELECT count(*) FROM p WHERE id = 9), (SELECT count(*) FROM p)", own)
                    .await
                    .unwrap_or_else(|e| panic!("{kind:?} own {own} {i}: the next statement: {e} {:?}; the statement stopped: {}", e.code, outcome(&r)));
                let rows = next.results[0].rows.iter().map(|r| r.iter().map(text).collect::<Vec<_>>()).collect::<Vec<_>>();
                let said = outcome(&r);
                match (own, r) {
                    (false, r) => {
                        match r {
                            Ok(_) => ran += 1,
                            Err(_) => stopped += 1,
                        }
                        assert_eq!(next.tx.status, db_client_lib::drivers::TxStatus::Idle, "{kind:?} {i}: left open after {said}");
                        continue;
                    }
                    (true, Ok(_)) => {
                        ran += 1;
                        assert_eq!(rows, [["1", "2"]], "{kind:?} own {i}: said done");
                    }
                    // SQLite's own rule: a DELETE interrupted inside a transaction rolls all of it
                    // back. It had been sent.
                    (true, Err(e)) if kind == DbKind::Sqlite && e.code.as_deref() == Some("SQLITE_INTERRUPT") => {
                        stopped += 1;
                        assert_eq!(rows, [["0", "2"]], "{kind:?} own {i}: {e}");
                        continue;
                    }
                    (true, Err(e)) => {
                        stopped += 1;
                        assert_eq!(rows, [["1", "3"]], "{kind:?} own {i}: said stopped: {e}");
                        assert_eq!(tx_of(&e).0, "active", "{kind:?} own {i}: {e}");
                    }
                }
                assert_eq!(next.tx.status, db_client_lib::drivers::TxStatus::Active, "{kind:?} own {i}: after {said}");
                t.ok("ROLLBACK").await;
            }
            println!("{kind:?} own {own}: stopped {stopped}, ran {ran}, {} presses, {:.1} s", presses.load(Ordering::SeqCst), began.elapsed().as_secs_f64());
            assert!(stopped > 0, "{kind:?} own {own}");
        }
    })
    .await;
}

/// Rounds of [`stops_one_after_another_leave_the_session_as_it_was`], about ten seconds in all.
/// Before the fix SQLite failed in about one round in 40; PostgreSQL's window is narrower (seen
/// once in 120 rounds of `a_late_stop_doesnt_reach_the_next_statement`). On MySQL a round now
/// and then takes several seconds: fewer rounds there.
fn rounds(kind: DbKind, own: bool) -> u64 {
    match (kind, own) {
        (DbKind::Sqlite, false) => 120,
        (DbKind::Postgres, false) => 40,
        (DbKind::Mysql, true) => 3,
        _ => 10,
    }
}

/// The rows of a statement's first result, as text.
fn cells(o: &db_client_lib::commands::query::ExecuteOutcome) -> Vec<Vec<String>> {
    let text = |c: &Cell| match c {
        Cell::Text(t) => t.clone(),
        other => format!("{other:?}"),
    };
    o.results[0].rows.iter().map(|r| r.iter().map(text).collect()).collect()
}

/// A table's changes saved in the user's own transaction (manual commit, a write of theirs
/// before), with "Stop" pressed again and again from a moment that moves through the save. Said
/// saved: the change waits in the transaction next to the user's write. Said stopped: only the
/// user's write is there, and no backup stays. Either way the transaction is still open and
/// commits with what it said. A cancel must not end what DBCubby sends itself around the change
/// (its savepoint, the RELEASE, the savepoint it reads the rows back behind): on PostgreSQL that
/// would fail the whole transaction, and the user's write would go with it.
#[tokio::test(flavor = "multi_thread")]
async fn grid_saves_stopped_in_the_users_transaction_keep_it() {
    use db_client_lib::commands::query::{cancel_in, execute_with, tx_end_in};
    use std::sync::atomic::{AtomicBool, Ordering};
    each_kind("grid_saves_stopped_in_the_users_transaction_keep_it", async |env, id, db, kind| {
        let t = env.tab(id).await;
        t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
        t.ok("CREATE TABLE c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES p(id) ON DELETE CASCADE)").await;
        let at = tref(kind, db, "p");
        let manual = |sql: &str| execute_with(&env.state, &t.sid, sql.to_owned(), None, None, true, None, Choice::Skip);
        let count = "SELECT (SELECT count(*) FROM p WHERE id = 9), (SELECT count(*) FROM p)";
        let reset = async || {
            for s in ["DELETE FROM p", "INSERT INTO p VALUES(1,1),(2,2)", "INSERT INTO c VALUES(10,1),(11,1),(12,2)"] {
                t.ok(s).await;
            }
            // The user's own, not committed.
            manual("INSERT INTO p VALUES(9,9)").await.unwrap();
        };
        // How long a save takes here, without "Stop".
        reset().await;
        let took = std::time::Instant::now();
        save_with(&env.state, &t.sid, &at, &[Change::Delete { key: kv("id=1") }], true, None, Choice::Auto).await.unwrap();
        let took = took.elapsed();
        tx_end_in(&env.state, &t.sid, false, None).await.unwrap();
        let (mut stopped, mut saved) = (0, 0);
        let began = std::time::Instant::now();
        let steps = grid_rounds(kind).min(50);
        for i in 0..grid_rounds(kind) {
            reset().await;
            let n = env.list(id).len();
            let over = AtomicBool::new(false);
            // From a moment that moves through the save and a little past it, then without a
            // break (at most 50: on MySQL each one that finds a query running opens a connection
            // for its KILL).
            let press = async {
                tokio::time::sleep(took * (5 * (i % steps)) as u32 / (4 * steps) as u32).await;
                for _ in 0..50 {
                    if over.load(Ordering::SeqCst) {
                        break;
                    }
                    let _ = cancel_in(&env.state, &t.sid).await;
                    tokio::task::yield_now().await;
                }
            };
            let save = async {
                let r = save_with(&env.state, &t.sid, &at, &[Change::Delete { key: kv("id=1") }], true, None, Choice::Auto).await;
                over.store(true, Ordering::SeqCst);
                r
            };
            let (r, ()) = tokio::join!(save, press);
            let said = match &r {
                Ok(o) => format!("saved, transaction {:?}", o.tx.status),
                Err(e) => format!("{e} {:?}, transaction {:?}", e.code, tx_of(e)),
            };
            let next = manual(count).await.unwrap_or_else(|e| panic!("{kind:?} {i}: the next statement: {e} {:?}; the save: {said}", e.code));
            let rows = cells(&next);
            match r {
                Ok(o) => {
                    saved += 1;
                    assert_eq!(o.tx.status, db_client_lib::drivers::TxStatus::Active, "{kind:?} {i}: {said}");
                    assert_eq!(rows, [["1", "2"]], "{kind:?} {i}: said saved");
                }
                // SQLite's own rule: a DELETE interrupted inside a transaction rolls all of it
                // back. It had been sent: as before. (An interrupted read leaves it open.)
                Err(e) if kind == DbKind::Sqlite && e.code.as_deref() == Some("SQLITE_INTERRUPT") && tx_of(&e).0 == "idle" => {
                    stopped += 1;
                    assert_eq!(rows, [["0", "2"]], "{kind:?} {i}: {said}");
                    // What the count opened (manual commit).
                    t.ok("ROLLBACK").await;
                    continue;
                }
                Err(e) => {
                    stopped += 1;
                    assert_eq!(rows, [["1", "3"]], "{kind:?} {i}: said stopped: {said}");
                    assert_eq!(tx_of(&e).0, "active", "{kind:?} {i}: {said}");
                    assert_eq!(env.list(id).len(), n, "{kind:?} {i}: a backup stayed; {said}");
                }
            }
            assert_eq!(next.tx.status, db_client_lib::drivers::TxStatus::Active, "{kind:?} {i}: after {said}");
            tx_end_in(&env.state, &t.sid, true, None).await.unwrap_or_else(|e| panic!("{kind:?} {i}: COMMIT: {e} {:?}; the save: {said}", e.code));
            assert_eq!(t.rows(count).await, rows, "{kind:?} {i}: after COMMIT; the save: {said}");
        }
        println!("{kind:?}: stopped {stopped}, saved {saved}, a save takes {:.1} ms, {:.1} s", took.as_secs_f64() * 1000.0, began.elapsed().as_secs_f64());
        assert!(stopped > 0 && saved > 0, "{kind:?}: stopped {stopped}, saved {saved}");
    })
    .await;
}

/// Rounds of [`grid_saves_stopped_in_the_users_transaction_keep_it`]. Before the fix PostgreSQL
/// failed in every run, at the latest in its 140th round; on MySQL each round opens connections
/// for its KILLs.
fn grid_rounds(kind: DbKind) -> u64 {
    match kind {
        DbKind::Postgres => 200,
        DbKind::Mysql => 20,
        _ => 100,
    }
}

/// "Stop" while a grid save in the user's own transaction is still reading the table's structure
/// (held up here by a lock on the catalog, as a slow server would): the save stops, and the
/// user's transaction stays as it was, with their write in it, and commits. PostgreSQL only: an
/// error anywhere in a transaction fails all of it there. Locking the catalog needs a superuser:
/// said with SKIPPED otherwise.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_reading_the_structure_keeps_the_users_transaction() {
    use db_client_lib::commands::query::{cancel_in, execute_with, tx_end_in};
    let name = "a_stop_while_reading_the_structure_keeps_the_users_transaction";
    own_db(DbKind::Postgres, name, async |env, id, db| {
        let t = env.tab(id).await;
        let locker = env.tab(id).await;
        t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
        t.ok("INSERT INTO p VALUES(1,1),(2,2)").await;
        let at = tref(DbKind::Postgres, db, "p");
        let manual = |sql: &str| execute_with(&env.state, &t.sid, sql.to_owned(), None, None, true, None, Choice::Skip);
        let count = "SELECT (SELECT count(*) FROM p WHERE id = 9), (SELECT count(*) FROM p)";
        // The user's own, not committed.
        manual("INSERT INTO p VALUES(9,9)").await.unwrap();
        locker.ok("BEGIN").await;
        if let Err(e) = locker.run_backup("LOCK TABLE pg_catalog.pg_attribute IN ACCESS EXCLUSIVE MODE", Choice::Skip).await {
            locker.ok("ROLLBACK").await;
            t.ok("ROLLBACK").await;
            return skipped(name, &format!("can't lock the catalog (needs a superuser): {e}"));
        }
        let change = [Change::Delete { key: kv("id=1") }];
        let save = save_with(&env.state, &t.sid, &at, &change, true, None, Choice::Auto);
        let press = async {
            // Once the save waits for the catalog, reading the table's structure.
            let waiting = "SELECT count(*) FROM pg_locks WHERE relation = 'pg_catalog.pg_attribute'::regclass AND NOT granted";
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while locker.rows(waiting).await != [["1"]] {
                assert!(std::time::Instant::now() < deadline, "the save never waited for the catalog");
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            cancel_in(&env.state, &t.sid).await.unwrap();
        };
        let both = async { tokio::join!(save, press) };
        let (r, ()) = tokio::time::timeout(std::time::Duration::from_secs(60), both).await.expect("the save came back");
        locker.ok("ROLLBACK").await;
        let e = r.map(|o| o.tx.status).expect_err("stopped while reading the structure");
        assert!(matches!(e.code.as_deref(), Some("57014" | "CANCELLED")), "{e} {:?}", e.code);
        assert_eq!(tx_of(&e).0, "active", "{e}");
        let next = manual(count).await.unwrap_or_else(|n| panic!("the next statement: {n} {:?}; the save: {e} {:?}", n.code, e.code));
        assert_eq!(cells(&next), [["1", "3"]], "the save: {e}");
        assert_eq!(next.tx.status, db_client_lib::drivers::TxStatus::Active);
        tx_end_in(&env.state, &t.sid, true, None).await.unwrap();
        assert_eq!(t.rows(count).await, [["1", "3"]]);
    })
    .await;
}

/// "Stop" around a statement in the user's own transaction, and COMMIT as soon as that "Stop" was
/// pressed, its cancel perhaps still on the way: the cancel never ends the COMMIT, which commits
/// what the transaction has. (On PostgreSQL a deferred trigger makes the COMMIT take a while, as
/// deferred checks do.)
#[tokio::test(flavor = "multi_thread")]
async fn a_late_stop_doesnt_reach_the_commit() {
    use db_client_lib::commands::query::{execute_with, tx_end_in};
    each_kind("a_late_stop_doesnt_reach_the_commit", async |env, id, _, kind| {
        let t = env.tab(id).await;
        t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
        if kind == DbKind::Postgres {
            t.ok("CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN PERFORM pg_sleep(0.02); RETURN NULL; END$$").await;
            t.ok("CREATE CONSTRAINT TRIGGER slow AFTER INSERT ON p DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.id = 9) EXECUTE FUNCTION slow()").await;
        }
        let manual = |sql: &str| execute_with(&env.state, &t.sid, sql.to_owned(), None, None, true, None, Choice::Skip);
        let (mut stopped, mut ran) = (0, 0);
        for i in 0..60u64 {
            t.ok("DELETE FROM p").await;
            t.ok("INSERT INTO p VALUES(1,1),(2,2)").await;
            // The user's own, not committed.
            manual("INSERT INTO p VALUES(9,9)").await.unwrap();
            // "Stop" as the app sends it, saying when its cancel has started out.
            let pressed = tokio::sync::Notify::new();
            let press = async {
                tokio::time::sleep(std::time::Duration::from_micros((i % 20) * 500)).await;
                let (conn, info) = env.state.session_entry(&t.sid).await.unwrap();
                let _ = info
                    .stop_with(async {
                        pressed.notify_one();
                        conn.cancel().await
                    })
                    .await;
            };
            let run = async {
                let r = manual("UPDATE p SET v = v + 1 WHERE id = 2").await;
                pressed.notified().await;
                let end = tx_end_in(&env.state, &t.sid, true, None).await;
                (r, end)
            };
            let ((r, end), ()) = tokio::join!(run, press);
            let said = outcome(&r);
            if matches!(&r, Err(e) if kind == DbKind::Sqlite && e.code.as_deref() == Some("SQLITE_INTERRUPT")) {
                // SQLite's own rule: an UPDATE interrupted inside a transaction rolls all of it
                // back. Nothing was left to commit.
                stopped += 1;
                continue;
            }
            let end = end.unwrap_or_else(|e| panic!("{kind:?} {i}: COMMIT: {e} {:?}; the statement before: {said}", e.code));
            assert_eq!(end.tx.status, db_client_lib::drivers::TxStatus::Idle, "{kind:?} {i}: {said}");
            let v = if r.is_ok() { "3" } else { "2" };
            match r {
                Ok(_) => ran += 1,
                Err(e) => {
                    stopped += 1;
                    assert!(matches!(e.code.as_deref(), Some("CANCELLED" | "57014" | "1317" | "1317 (70100)")), "{kind:?} {i}: {said}");
                }
            }
            assert_eq!(t.rows("SELECT (SELECT count(*) FROM p WHERE id = 9), (SELECT v FROM p WHERE id = 2)").await, [["1", v]], "{kind:?} {i}: {said}");
        }
        println!("{kind:?}: stopped {stopped}, ran {ran}");
    })
    .await;
}

/// 1.15.1: the statement's own table. Row level security that counts for its owner too (`FORCE`)
/// hides rows that TRUNCATE, DROP and ALTER change all the same: asked about, nothing run.
/// UPDATE and DELETE only reach the rows it shows: backed up as before. Unless the policies are
/// written per statement and nothing in it reads the table's columns: then they reach hidden
/// rows too, so where whole tables would be backed up that is asked about first.
#[tokio::test]
async fn pg_own_table_row_security() {
    own_db(DbKind::Postgres, "pg_own_table_row_security", async |env, id, db| {
        let root = env.tab(id).await;
        let (role, pw) = (format!("{db}_o"), short());
        root.ok(&format!("CREATE ROLE {role} LOGIN PASSWORD '{pw}'")).await;
        root.ok(&format!("CREATE SCHEMA s AUTHORIZATION {role}")).await;
        let cfg = env.state.store.get(id).await.unwrap();
        let own = env.add(ConnectionConfig { id: String::new(), user: Some(role.clone()), ..cfg }, Some(pw)).await;
        let tab = env.tab(&own).await;
        for s in [
            "CREATE TABLE s.t(id int PRIMARY KEY, v int, w text)",
            "INSERT INTO s.t SELECT i, i, 'w' FROM generate_series(1, 10) i",
            "ALTER TABLE s.t ENABLE ROW LEVEL SECURITY",
            "ALTER TABLE s.t FORCE ROW LEVEL SECURITY",
            "CREATE POLICY p ON s.t USING (id <= 3)",
        ] {
            tab.ok(s).await;
        }
        assert_eq!(tab.rows("SELECT count(*) FROM s.t").await, [["3"]]);
        let all = "SELECT string_agg(concat_ws(',', id, v, w), ' ' ORDER BY id) FROM s.t";
        let was = root.rows(all).await;
        for sql in [
            "TRUNCATE s.t",
            "DROP TABLE s.t",
            "DROP SCHEMA s CASCADE",
            "ALTER TABLE s.t DROP COLUMN w",
            "ALTER TABLE s.t ALTER v TYPE bigint",
            "ALTER TABLE s.t ALTER v TYPE text USING 'x'",
            "DELETE FROM s.t WHERE id = 1; TRUNCATE s.t",
            "UPDATE s.t SET w = 'x'",
            "DELETE FROM s.t",
        ] {
            let e = tab.run_backup(sql, Choice::Auto).await.unwrap_err();
            assert_eq!(why(&e), serde_json::json!({ "why": "rowsHidden", "table": "s.t" }), "{sql}");
            assert_eq!(root.rows(all).await, was, "{sql}");
            assert!(env.list(&own).is_empty(), "{sql}");
        }
        // The rows it doesn't show aren't touched by these.
        for sql in ["UPDATE s.t SET w = 'x' WHERE v > 0", "DELETE FROM s.t WHERE id = 1", "INSERT INTO s.t VALUES (2, 5, 'y') ON CONFLICT (id) DO UPDATE SET v = 9"] {
            tab.run_backup(sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
        assert_eq!(env.list(&own).len(), 3);
        assert_eq!(root.rows("SELECT count(*) FROM s.t WHERE w = 'w'").await, [["7"]]);
        // Without FORCE the owner sees every row.
        tab.ok("ALTER TABLE s.t NO FORCE ROW LEVEL SECURITY").await;
        tab.run_backup("TRUNCATE s.t", Choice::Auto).await.unwrap();
        assert_eq!(env.last(&own).tables[0].rows, 9);
        // SELECT shows 3 rows of 10, UPDATE and DELETE may change any: `p` with a key, `k` without.
        tab.ok("CREATE TABLE s.o(id int PRIMARY KEY)").await;
        tab.ok("INSERT INTO s.o VALUES (1)").await;
        for t in ["p", "k"] {
            let key = if t == "p" { " PRIMARY KEY" } else { "" };
            for s in [
                format!("CREATE TABLE s.{t}(id int{key}, v int)"),
                format!("INSERT INTO s.{t} SELECT i, 0 FROM generate_series(1, 10) i"),
                format!("ALTER TABLE s.{t} ENABLE ROW LEVEL SECURITY"),
                format!("ALTER TABLE s.{t} FORCE ROW LEVEL SECURITY"),
                format!("CREATE POLICY r ON s.{t} FOR SELECT USING (id <= 3)"),
                format!("CREATE POLICY u ON s.{t} FOR UPDATE USING (true)"),
                format!("CREATE POLICY d ON s.{t} FOR DELETE USING (true)"),
                format!("CREATE POLICY i ON s.{t} FOR INSERT WITH CHECK (true)"),
            ] {
                tab.ok(&s).await;
            }
        }
        let both = "SELECT (SELECT string_agg(id || ',' || v, ' ' ORDER BY id) FROM s.p), (SELECT string_agg(id || ',' || v, ' ' ORDER BY id) FROM s.k), (SELECT count(*) FROM s.o)";
        let was = root.rows(both).await;
        let kept = env.list(&own).len();
        let mut asked = Vec::new();
        for (t, sql) in [
            ("p", "DELETE FROM s.p"),
            ("p", "UPDATE s.p SET v = 1"),
            ("p", "DELETE FROM s.p USING s.o"),
            ("p", "DELETE FROM s.p USING s.o WHERE s.o.id = 1"),
            ("p", "UPDATE s.p SET v = 1 FROM s.o"),
            ("p", "WITH x AS (DELETE FROM s.p) SELECT 1"),
            ("p", "WITH x AS (SELECT 1) DELETE FROM s.p"),
            ("p", "WITH x AS (DELETE FROM s.p) INSERT INTO s.p VALUES (11, 1)"),
            ("p", "WITH x AS (DELETE FROM s.p) INSERT INTO s.p VALUES (11, 1) ON CONFLICT (id) DO UPDATE SET v = 1"),
            ("p", "WITH x AS (UPDATE s.p SET v = 1) INSERT INTO s.p VALUES (11, 1) ON CONFLICT (id) DO UPDATE SET v = 1"),
            ("p", "INSERT INTO s.p VALUES (2, 1) ON CONFLICT (id) DO UPDATE SET v = 1; UPDATE s.p SET v = 1"),
            ("p", "MERGE INTO s.p USING s.o ON true WHEN MATCHED THEN UPDATE SET v = 1"),
            ("p", "MERGE INTO s.p USING s.o ON true WHEN MATCHED THEN DELETE"),
            ("p", "EXPLAIN ANALYZE DELETE FROM s.p"),
            ("k", "DELETE FROM s.k"),
            ("k", "DELETE FROM s.k WHERE true"),
            ("k", "UPDATE s.k SET v = 1 WHERE now() > '2000-01-01'"),
            // Reaches no hidden row. Can't be told apart here, so asked about as well.
            ("k", "DELETE FROM s.k WHERE id = 1"),
        ] {
            asked.push((t, sql, tab.run_backup(sql, Choice::Auto).await, root.rows(both).await));
        }
        let param = || db_client_lib::commands::query::Bound {
            params: vec![db_client_lib::commands::query::QueryParam { name: "1".into(), ty: "number".into(), value: "1".into() }],
            source: "DELETE FROM s.p WHERE :a = 1".into(),
        };
        let r = db_client_lib::commands::query::execute_with(&env.state, &tab.sid, "DELETE FROM s.p WHERE $1::int = 1".into(), Some(param()), None, false, None, Choice::Auto).await;
        asked.push(("p", "with a parameter", r, root.rows(both).await));
        for (t, sql, r, now) in asked {
            let e = r.err().unwrap_or_else(|| panic!("{sql}: ran, {now:?}"));
            assert_eq!(why(&e), serde_json::json!({ "why": "rowsHidden", "table": format!("s.{t}") }), "{sql}");
            assert_eq!(now, was, "{sql}");
        }
        // Rows mode counts afterwards: undone.
        for sql in ["DELETE FROM s.p WHERE true", "UPDATE s.p SET v = 1 WHERE true"] {
            let e = tab.run_backup(sql, Choice::Auto).await.unwrap_err();
            assert_eq!(why(&e), serde_json::json!({ "why": "moreRows", "backed": 3, "changed": 10 }), "{sql}");
            assert_eq!(root.rows(both).await, was, "{sql}");
        }
        // A trigger changes another table, which is then backed up too: whole tables from here on.
        for s in [
            "CREATE TABLE s.log(n int)",
            "CREATE FUNCTION s.note() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN INSERT INTO s.log VALUES (1); RETURN NULL; END'",
            "CREATE TRIGGER note AFTER DELETE ON s.p FOR EACH STATEMENT EXECUTE FUNCTION s.note()",
        ] {
            tab.ok(s).await;
        }
        let e = db_client_lib::commands::query::execute_cover(&env.state, &tab.sid, "DELETE FROM s.p WHERE true".into(), vec!["s.log".into()]).await.unwrap_err();
        assert_eq!(why(&e), serde_json::json!({ "why": "rowsHidden", "table": "s.p" }));
        assert_eq!(root.rows(both).await, was);
        tab.ok("DROP TRIGGER note ON s.p").await;
        assert_eq!(env.list(&own).len(), kept);
        // Not asked about: a condition on the columns only reaches the rows it shows; an upsert
        // is refused by the server when it meets a hidden row.
        for (sql, rows, changed) in [
            ("UPDATE s.p SET v = 2 WHERE id IN (2, 5)", 1, "1"),
            ("DELETE FROM s.p WHERE id > 2", 1, "2"),
            ("INSERT INTO s.p VALUES (1, 7) ON CONFLICT (id) DO UPDATE SET v = 7", 2, "3"),
        ] {
            tab.run_backup(sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            assert_eq!(env.last(&own).tables[0].rows, rows, "{sql}");
            assert_eq!(root.rows("SELECT 10 - count(*) FROM s.p WHERE v = 0").await, [[changed]], "{sql}");
        }
        let now = root.rows(both).await;
        tab.run_backup("INSERT INTO s.p VALUES (5, 7) ON CONFLICT (id) DO UPDATE SET v = 7", Choice::Auto).await.unwrap_err();
        assert_eq!(root.rows(both).await, now);
        // Every row seen: no row level security, BYPASSRLS, an owner without FORCE.
        let again = "INSERT INTO s.p SELECT i, 0 FROM generate_series(1, 10) i ON CONFLICT (id) DO UPDATE SET v = 0";
        tab.run_backup("UPDATE s.o SET id = 2", Choice::Auto).await.unwrap();
        tab.run_backup("DELETE FROM s.o", Choice::Auto).await.unwrap();
        assert_eq!(env.last(&own).tables[0].rows, 1);
        let (by, pw) = (format!("{db}_b"), short());
        for s in [format!("CREATE ROLE {by} LOGIN BYPASSRLS PASSWORD '{pw}'"), format!("GRANT USAGE ON SCHEMA s TO {by}"), format!("GRANT ALL ON s.p TO {by}")] {
            root.ok(&s).await;
        }
        let cfg = env.state.store.get(id).await.unwrap();
        let sees = env.add(ConnectionConfig { id: String::new(), user: Some(by.clone()), ..cfg }, Some(pw)).await;
        let all_rows = env.tab(&sees).await;
        for (t, conn) in [(&all_rows, &sees), (&tab, &own)] {
            if conn == &sees {
                tab.ok("ALTER TABLE s.p FORCE ROW LEVEL SECURITY").await;
            } else {
                tab.ok("ALTER TABLE s.p NO FORCE ROW LEVEL SECURITY").await;
            }
            for sql in ["UPDATE s.p SET v = 1", "DELETE FROM s.p"] {
                root.ok(again).await;
                t.run_backup(sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
                assert_eq!(env.last(conn).tables[0].rows, 10, "{sql}");
            }
        }
        root.ok(&format!("DROP OWNED BY {by} CASCADE")).await;
        root.ok(&format!("DROP ROLE {by}")).await;
        root.ok(&format!("DROP OWNED BY {role} CASCADE")).await;
        root.ok(&format!("DROP ROLE {role}")).await;
    })
    .await;
}

/// SQLite columns named `true` / `false`: a rows backup goes back. (`CREATE TABLE … AS SELECT`
/// names such columns `column1`, `column2`.)
#[tokio::test]
async fn sqlite_true_false_columns_restore() {
    own_db(DbKind::Sqlite, "sqlite_true_false_columns_restore", async |env, id, _| {
        let t = env.tab(id).await;
        t.ok(r#"CREATE TABLE tf(id int PRIMARY KEY, "true" int, "false" text, "TRUE2" int)"#).await;
        t.ok(r#"INSERT INTO tf VALUES(1, 1, 'a', 7),(2, 0, 'b', 8),(3, 1, 'c', 9)"#).await;
        let before = t.rows(r#"SELECT id, "true", "false", "TRUE2" FROM tf ORDER BY id"#).await;
        t.run_backup(r#"UPDATE tf SET "true" = 5, "false" = 'z' WHERE id < 3"#, Choice::Auto).await.unwrap();
        t.run_backup("DELETE FROM tf WHERE id = 3", Choice::Auto).await.unwrap();
        // Newest first.
        let list = env.list(id);
        assert_eq!(list.len(), 2);
        for e in list.iter().rev() {
            env.restore(&env.request(id, e)).await;
        }
        assert_eq!(t.rows(r#"SELECT id, "true", "false", "TRUE2" FROM tf ORDER BY id"#).await, before);
    })
    .await;
}
