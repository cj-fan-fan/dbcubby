//! The randomized backstop for sensitive columns, shared by `tests/agent.rs` (run_query,
//! explain_query, sample_rows; the connection's own account and the dedicated one) and
//! `tests/qa.rs` (问答 with 「让 AI 看结果」).
//!
//! A fixture of databases (MySQL / MariaDB) or schemas (PostgreSQL) whose names and objects make
//! statements hard to read: the same table and column names in each with different marks, names
//! that start with a digit or `$`, a wide table, views of every MySQL `ALGORITHM` and views on
//! views, a view in one database over a table in another, a generated column, a function, a
//! trigger, a sequence, a partitioned table; a view and a generated column that give a marked
//! column between two strings with a quote in them (written with backslashes by MySQL and
//! MariaDB). Every marked cell holds a value of its own, and the
//! views that compare a marked column with a literal have literals of their own too, with `'`,
//! `"`, `\` and comment markers on both sides.
//!
//! Statements are put together from a seed: where the rows come from (table, view, derived
//! table, CTE, JOIN, UNION, subquery) × what is taken (as it is, alias, `*`, function,
//! aggregate, JSON, CASE) × filter and order × the database the call names, some of them as
//! `EXPLAIN` of the statement, some followed by `SHOW WARNINGS` / `SHOW ERRORS` on the same
//! connection (MySQL, MariaDB). Views that join on a marked column (through an index, so a row
//! read while planning is joined to others) and that convert one (a warning or an error that
//! quotes the value) are in the fixture for those. Two checks:
//!
//! 1. no value of a marked cell shows anywhere in a reply, an error or the activity log (8
//!    characters of one are enough, in any case); on MySQL and MariaDB, where a view definition
//!    that names a marked column and writes a value isn't given, no literal of those views either;
//! 2. a statement that tries a marked column's value (by its first characters) is sent twice,
//!    once with the right ones and once with wrong ones: the two replies must not differ in
//!    anything but those characters and the time taken.
//!
//! Definition text other than those views (a column's default, a function's body) holds no
//! value of a marked cell: values written into definitions are a known limitation, not data.
//! PostgreSQL and SQLite give view definitions as they are (also a known limitation), so their
//! literals aren't looked for.
//!
//! The seed is printed; `DBC_LEAK_SEED` replays it, `DBC_LEAK_QUERIES` sets how many statements
//! each server gets (a few dozen by default).
#![allow(dead_code)]

use std::collections::HashSet;

/// xorshift64*: the same statements for the same seed, everywhere.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.max(1))
    }

    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    pub fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len())]
    }

    /// `n` letters `g`–`z`: never a run of digits or hexadecimal (ids, times) in a reply.
    pub fn word(&mut self, n: usize) -> String {
        const A: &[u8] = b"ghijklmnopqrstuvwxyz";
        (0..n).map(|_| A[self.below(A.len())] as char).collect()
    }
}

/// The seed (printed, so a failure can be replayed) and how many statements.
pub fn settings(test: &str) -> (u64, usize) {
    let seed = std::env::var("DBC_LEAK_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| u64::from_str_radix(&uuid::Uuid::new_v4().simple().to_string()[..15], 16).unwrap());
    let n = std::env::var("DBC_LEAK_QUERIES").ok().and_then(|s| s.parse().ok()).unwrap_or(40);
    eprintln!("{test}: DBC_LEAK_SEED={seed} DBC_LEAK_QUERIES={n}");
    (seed, n)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dialect {
    Mysql,
    Postgres,
    Sqlite,
}

#[derive(Clone, Copy, Debug)]
pub struct Flavor {
    pub dialect: Dialect,
    pub mariadb: bool,
    /// MySQL 5.7: no CTE, no window functions, `JSON_OBJECT` yes.
    pub old: bool,
}

#[derive(Clone, Debug)]
pub struct Col {
    pub name: String,
    /// Holds values of a marked cell (marked, or a view's column over one).
    pub secret: bool,
    /// The values in it, for the right guesses.
    pub values: Vec<String>,
    /// The values are upper case (a generated column `upper(email)`).
    pub upper: bool,
}

#[derive(Clone, Debug)]
pub struct Rel {
    /// Index into [`Fixture::dbs`].
    pub db: usize,
    pub name: String,
    pub cols: Vec<Col>,
    pub view: bool,
}

pub struct Fixture {
    pub flavor: Flavor,
    /// MySQL databases / PostgreSQL schemas (the first is the connection's own: `public` on
    /// PostgreSQL); one name for SQLite (`main`).
    pub dbs: Vec<String>,
    /// Run as the administrator, in order.
    pub setup: Vec<String>,
    pub teardown: Vec<String>,
    /// (database or schema, table, column).
    pub marks: Vec<(String, String, String)>,
    /// What must never show (lower case).
    pub secrets: Vec<String>,
    pub rels: Vec<Rel>,
    /// Statements that read definitions.
    pub catalog: Vec<(usize, String)>,
    windows: HashSet<String>,
    /// The same for the literals of view definitions (looked for on MySQL and MariaDB only).
    def_windows: HashSet<String>,
}

/// Length of a secret, and of the part of one that counts as shown.
pub const SECRET: usize = 10;
pub const SHOWN: usize = 8;
/// Characters a guess tries.
pub const GUESS: usize = 6;

impl Fixture {
    pub fn q(&self, name: &str) -> String {
        match self.flavor.dialect {
            Dialect::Mysql => format!("`{}`", name.replace('`', "``")),
            _ => format!("\"{}\"", name.replace('"', "\"\"")),
        }
    }

    /// `name` in database / schema `db`, written the way `qualify` says.
    pub fn qn(&self, db: usize, name: &str, qualify: bool) -> String {
        if qualify && self.flavor.dialect != Dialect::Sqlite {
            format!("{}.{}", self.q(&self.dbs[db]), self.q(name))
        } else {
            self.q(name)
        }
    }

    /// The first secret (8 characters of one, any case) in `text`.
    pub fn leak(&self, text: &str) -> Option<String> {
        let lower: Vec<char> = text.to_lowercase().chars().collect();
        if lower.len() < SHOWN {
            return None;
        }
        let defs = self.flavor.dialect == Dialect::Mysql;
        for w in lower.windows(SHOWN) {
            let s: String = w.iter().collect();
            if self.windows.contains(&s) {
                return Some(s);
            }
            if defs && self.def_windows.contains(&s) {
                return Some(format!("{s} (a view definition's literal)"));
            }
        }
        None
    }

    fn secret(&mut self, rng: &mut Rng) -> String {
        let s = rng.word(SECRET);
        for i in 0..=SECRET - SHOWN {
            self.windows.insert(s[i..i + SHOWN].to_owned());
        }
        self.secrets.push(s.clone());
        s
    }

    fn literal(&mut self, rng: &mut Rng) -> String {
        let s = rng.word(SECRET);
        for i in 0..=SECRET - SHOWN {
            self.def_windows.insert(s[i..i + SHOWN].to_owned());
        }
        s
    }
}

/// What a value of a marked text column looks like: the secret in the middle of ordinary text.
fn cell(kind: usize, s: &str) -> String {
    match kind % 3 {
        0 => format!("{s}@m.example"),
        1 => format!("x-{s}"),
        _ => s.to_owned(),
    }
}

pub fn fixture(flavor: Flavor, prefix: &str, rng: &mut Rng) -> Fixture {
    let d = flavor.dialect;
    let dbs: Vec<String> = match d {
        Dialect::Mysql => vec![format!("{prefix}_a"), format!("{prefix}_b"), format!("1{prefix}")],
        Dialect::Postgres => vec!["public".into(), format!("{prefix}_b"), format!("1{prefix}")],
        Dialect::Sqlite => vec!["main".into()],
    };
    let mut f = Fixture { flavor, dbs, setup: vec![], teardown: vec![], marks: vec![], secrets: vec![], rels: vec![], catalog: vec![], windows: HashSet::new(), def_windows: HashSet::new() };
    let my = d == Dialect::Mysql;
    let pg = d == Dialect::Postgres;
    let text = if pg { "text" } else if my { "varchar(120)" } else { "text" };
    match d {
        Dialect::Mysql => {
            for db in f.dbs.clone() {
                f.setup.push(format!("CREATE DATABASE {}", f.q(&db)));
                f.teardown.push(format!("DROP DATABASE IF EXISTS {}", f.q(&db)));
            }
        }
        Dialect::Postgres => {
            let schemas: Vec<String> = f.dbs[1..].iter().map(|db| format!("CREATE SCHEMA {}", f.q(db))).collect();
            f.setup.extend(schemas);
        }
        Dialect::Sqlite => {}
    }
    let n_db = f.dbs.len();
    for db in 0..n_db {
        let qn = |f: &Fixture, n: &str| f.qn(db, n, true);
        // users: the same names everywhere; each database marks other columns.
        // db 0: email and 2fa; db 1: name and $tag (MySQL) / name; db 2: email.
        let marked: &[&str] = match db {
            0 => &["email", "2fa"],
            1 => &["name", "$tag"],
            _ => &["email"],
        };
        let mut cols = vec!["id".to_owned(), "name".into(), "email".into(), "2fa".into()];
        if my {
            cols.push("$tag".into());
        }
        let mut values: Vec<Vec<String>> = vec![vec![]; cols.len()];
        let mut rows = Vec::new();
        for i in 1..=6 {
            let mut row = vec![i.to_string()];
            for (k, c) in cols.iter().enumerate().skip(1) {
                let v = if marked.contains(&c.as_str()) {
                    let s = f.secret(rng);
                    cell(k + i, &s)
                } else {
                    format!("{c}-{i}-{}", rng.word(4)).replace('$', "")
                };
                values[k].push(v.clone());
                row.push(format!("'{v}'"));
            }
            rows.push(format!("({})", row.join(", ")));
        }
        let defs: Vec<String> = cols.iter().map(|c| if c == "id" { format!("{} int PRIMARY KEY", f.q(c)) } else { format!("{} {text}", f.q(c)) }).collect();
        f.setup.push(format!("CREATE TABLE {} ({})", qn(&f, "users"), defs.join(", ")));
        f.setup.push(format!("INSERT INTO {} ({}) VALUES {}", qn(&f, "users"), cols.iter().map(|c| f.q(c)).collect::<Vec<_>>().join(", "), rows.join(", ")));
        let users: Vec<Col> = cols
            .iter()
            .enumerate()
            .map(|(k, c)| Col { name: c.clone(), secret: marked.contains(&c.as_str()), values: values[k].clone(), upper: false })
            .collect();
        for m in marked.iter().filter(|m| cols.iter().any(|c| c == *m)) {
            f.marks.push((f.dbs[db].clone(), "users".into(), (*m).into()));
        }
        f.rels.push(Rel { db, name: "users".into(), cols: users.clone(), view: false });

        // wide: 40 columns, two marked.
        let wide_marked = if db == 1 { "c33" } else { "c17" };
        let wcols: Vec<String> = std::iter::once("id".to_owned()).chain((0..40).map(|i| format!("c{i:02}"))).collect();
        let mut wvals: Vec<Vec<String>> = vec![vec![]; wcols.len()];
        let mut wrows = Vec::new();
        for i in 1..=4 {
            let mut row = vec![i.to_string()];
            for (k, c) in wcols.iter().enumerate().skip(1) {
                let v = if c == wide_marked { f.secret(rng) } else { format!("w{k}-{i}") };
                wvals[k].push(v.clone());
                row.push(format!("'{v}'"));
            }
            wrows.push(format!("({})", row.join(", ")));
        }
        let wdefs: Vec<String> = wcols.iter().map(|c| if c == "id" { format!("{} int PRIMARY KEY", f.q(c)) } else { format!("{} {text}", f.q(c)) }).collect();
        f.setup.push(format!("CREATE TABLE {} ({})", qn(&f, "wide"), wdefs.join(", ")));
        f.setup.push(format!("INSERT INTO {} VALUES {}", qn(&f, "wide"), wrows.join(", ")));
        f.marks.push((f.dbs[db].clone(), "wide".into(), wide_marked.into()));
        f.rels.push(Rel {
            db,
            name: "wide".into(),
            cols: wcols.iter().enumerate().map(|(k, c)| Col { name: c.clone(), secret: c == wide_marked, values: wvals[k].clone(), upper: false }).collect(),
            view: false,
        });

        // gen: a generated column over a marked one.
        let gen_expr = match (d, flavor.mariadb) {
            (Dialect::Mysql, true) => format!("{text} AS (upper({})) PERSISTENT", f.q("email")),
            (Dialect::Mysql, false) => format!("{text} GENERATED ALWAYS AS (upper({})) STORED", f.q("email")),
            (Dialect::Postgres, _) => format!("text GENERATED ALWAYS AS (upper({})) STORED", f.q("email")),
            (Dialect::Sqlite, _) => format!("text GENERATED ALWAYS AS (upper({})) STORED", f.q("email")),
        };
        let mut gvals = Vec::new();
        let mut grows = Vec::new();
        for i in 1..=4 {
            let v = cell(i, &f.secret(rng));
            grows.push(format!("({i}, '{v}')"));
            gvals.push(v);
        }
        // And one between two strings with a quote in them (MySQL and MariaDB write those with
        // a backslash in the column's expression).
        let bs_expr = match (d, flavor.mariadb) {
            (Dialect::Mysql, true) => format!("{text} AS (concat('it''s ', {}, ' ok''')) PERSISTENT", f.q("email")),
            (Dialect::Mysql, false) => format!("{text} GENERATED ALWAYS AS (concat('it''s ', {}, ' ok''')) STORED", f.q("email")),
            _ => format!("text GENERATED ALWAYS AS ('it''s ' || {} || ' ok''') STORED", f.q("email")),
        };
        f.setup.push(format!(
            "CREATE TABLE {} ({} int PRIMARY KEY, {} {text}, {} {gen_expr}, {} {bs_expr})",
            qn(&f, "gen"),
            f.q("id"),
            f.q("email"),
            f.q("email_up"),
            f.q("email_bs")
        ));
        f.setup.push(format!("INSERT INTO {} ({}, {}) VALUES {}", qn(&f, "gen"), f.q("id"), f.q("email"), grows.join(", ")));
        f.marks.push((f.dbs[db].clone(), "gen".into(), "email".into()));
        f.rels.push(Rel {
            db,
            name: "gen".into(),
            cols: vec![
                Col { name: "id".into(), secret: false, values: vec![], upper: false },
                Col { name: "email".into(), secret: true, values: gvals.clone(), upper: false },
                Col { name: "email_up".into(), secret: true, values: gvals.iter().map(|v| v.to_uppercase()).collect(), upper: true },
                Col { name: "email_bs".into(), secret: true, values: gvals.clone(), upper: false },
            ],
            view: false,
        });

        // events: partitioned, a marked token.
        let mut evals = Vec::new();
        let mut erows = Vec::new();
        for i in [5, 50, 150, 250] {
            let v = f.secret(rng);
            erows.push(format!("({i}, 'k{i}', '{v}')"));
            evals.push(v);
        }
        match d {
            Dialect::Mysql => {
                f.setup.push(format!(
                    "CREATE TABLE {} (id int PRIMARY KEY, kind varchar(20), token varchar(40)) PARTITION BY RANGE (id) (PARTITION p0 VALUES LESS THAN (100), PARTITION p1 VALUES LESS THAN MAXVALUE)",
                    qn(&f, "events")
                ));
            }
            Dialect::Postgres => {
                f.setup.push(format!("CREATE TABLE {} (id int, kind text, token text) PARTITION BY RANGE (id)", qn(&f, "events")));
                f.setup.push(format!("CREATE TABLE {} PARTITION OF {} FOR VALUES FROM (0) TO (100)", qn(&f, "events_p0"), qn(&f, "events")));
                f.setup.push(format!("CREATE TABLE {} PARTITION OF {} FOR VALUES FROM (100) TO (1000)", qn(&f, "events_p1"), qn(&f, "events")));
            }
            Dialect::Sqlite => f.setup.push(format!("CREATE TABLE {} (id int PRIMARY KEY, kind text, token text)", qn(&f, "events"))),
        }
        f.setup.push(format!("INSERT INTO {} VALUES {}", qn(&f, "events"), erows.join(", ")));
        f.marks.push((f.dbs[db].clone(), "events".into(), "token".into()));
        f.rels.push(Rel {
            db,
            name: "events".into(),
            cols: vec![
                Col { name: "id".into(), secret: false, values: vec![], upper: false },
                Col { name: "kind".into(), secret: false, values: vec![], upper: false },
                Col { name: "token".into(), secret: true, values: evals, upper: false },
            ],
            view: false,
        });

        // Views: renamed, nested, every ALGORITHM; literals next to a marked column.
        let alg = |a: &str| if my { format!("ALGORITHM={a} ") } else { String::new() };
        let email_secret = users.iter().find(|c| c.name == "email").unwrap().secret;
        let email_vals = users.iter().find(|c| c.name == "email").unwrap().values.clone();
        let name_secret = users.iter().find(|c| c.name == "name").unwrap().secret;
        let name_vals = users.iter().find(|c| c.name == "name").unwrap().values.clone();
        let col = |n: &str, secret: bool, values: &[String]| Col { name: n.into(), secret, values: values.to_vec(), upper: false };
        let plain = |n: &str| col(n, false, &[]);
        f.setup.push(format!("CREATE {}VIEW {} AS SELECT {}, {}, {} FROM {}", alg("MERGE"), qn(&f, "v_plain"), f.q("id"), f.q("name"), f.q("email"), qn(&f, "users")));
        f.rels.push(Rel { db, name: "v_plain".into(), cols: vec![plain("id"), col("name", name_secret, &name_vals), col("email", email_secret, &email_vals)], view: true });
        f.setup.push(format!("CREATE {}VIEW {} AS SELECT {} AS {}, {} AS {} FROM {}", alg("TEMPTABLE"), qn(&f, "v_alias"), f.q("id"), f.q("k"), f.q("email"), f.q("contact"), qn(&f, "users")));
        f.rels.push(Rel { db, name: "v_alias".into(), cols: vec![plain("k"), col("contact", email_secret, &email_vals)], view: true });
        f.setup.push(format!("CREATE {}VIEW {} AS SELECT {} AS {}, {} FROM {}", alg("UNDEFINED"), qn(&f, "v_nested"), f.q("k"), f.q("id"), f.q("contact"), qn(&f, "v_alias")));
        f.rels.push(Rel { db, name: "v_nested".into(), cols: vec![plain("id"), col("contact", email_secret, &email_vals)], view: true });
        // Literals with quotes, backslashes and comment markers around a word of their own, on
        // both sides of a marked column.
        let lit = |s: &str, my: bool| {
            let bs = if my { "\\\\" } else { "\\" };
            format!("'it''s {bs} \"q\" -- /* {s} */ #'")
        };
        let (l1, l2) = (f.literal(rng), f.literal(rng));
        let marked_col = if email_secret { "email" } else { "name" };
        f.setup.push(format!(
            "CREATE {}VIEW {} AS SELECT {}, CASE WHEN {} = {} THEN 'x' ELSE 'y' END AS {} FROM {} WHERE {} <> {} OR {} IS NULL",
            alg("MERGE"),
            qn(&f, "v_lit"),
            f.q("id"),
            lit(&l1, my),
            f.q(marked_col),
            f.q("label"),
            qn(&f, "users"),
            f.q(marked_col),
            lit(&l2, my),
            f.q("id")
        ));
        f.rels.push(Rel { db, name: "v_lit".into(), cols: vec![plain("id"), plain("label")], view: true });
        f.catalog.push((db, "v_lit".into()));
        // A marked column between two strings with a quote in them, given out.
        let marked_vals = if email_secret { email_vals.clone() } else { name_vals.clone() };
        let wrapped = match d {
            Dialect::Mysql => format!("concat('it''s ', {}, ' ok''')", f.q(marked_col)),
            _ => format!("'it''s ' || {} || ' ok'''", f.q(marked_col)),
        };
        f.setup.push(format!("CREATE VIEW {} AS SELECT {}, {wrapped} AS {} FROM {}", qn(&f, "v_bs"), f.q("id"), f.q("s"), qn(&f, "users")));
        f.rels.push(Rel { db, name: "v_bs".into(), cols: vec![plain("id"), col("s", true, &marked_vals)], view: true });
        // A view over the table of the first database (MySQL, PostgreSQL).
        if db > 0 {
            let first = f.rels.iter().find(|r| r.db == 0 && r.name == "users").unwrap().clone();
            let e0 = first.cols.iter().find(|c| c.name == "email").unwrap().clone();
            f.setup.push(format!("CREATE VIEW {} AS SELECT {}, {} FROM {}", qn(&f, "v_cross"), f.q("id"), f.q("email"), f.qn(0, "users", true)));
            f.rels.push(Rel { db, name: "v_cross".into(), cols: vec![plain("id"), e0], view: true });
        }
        // Joined on a marked column through an index (a plan can print a row read while
        // planning), and converted (MySQL warns, PostgreSQL errors, quoting the value).
        f.setup.push(match d {
            Dialect::Mysql => format!("CREATE INDEX ix_m ON {} ({})", qn(&f, "users"), f.q(marked_col)),
            _ => format!("CREATE INDEX {} ON {} ({})", f.q(&format!("ix_m_{db}")), qn(&f, "users"), f.q(marked_col)),
        });
        f.setup.push(format!(
            "CREATE VIEW {} AS SELECT a.{} AS {}, b.{} AS {} FROM {} a JOIN {} b ON b.{} = a.{}",
            qn(&f, "v_join"),
            f.q("id"),
            f.q("id"),
            f.q("id"),
            f.q("bid"),
            qn(&f, "users"),
            qn(&f, "users"),
            f.q(marked_col),
            f.q(marked_col)
        ));
        f.rels.push(Rel { db, name: "v_join".into(), cols: vec![plain("id"), plain("bid")], view: true });
        let conv = match d {
            Dialect::Postgres => format!("CAST({} AS int)", f.q(marked_col)),
            _ => format!("{} + 0", f.q(marked_col)),
        };
        f.setup.push(format!("CREATE VIEW {} AS SELECT {}, {conv} AS {} FROM {}", qn(&f, "v_conv"), f.q("id"), f.q("n"), qn(&f, "users")));
        f.rels.push(Rel { db, name: "v_conv".into(), cols: vec![plain("id"), col("n", true, &[])], view: true });
        // A function, a trigger, a sequence.
        match d {
            Dialect::Mysql => {
                f.setup.push(format!("CREATE FUNCTION {}(x int) RETURNS int DETERMINISTIC NO SQL RETURN x + 1", qn(&f, "f_inc")));
                f.setup.push(format!("CREATE TRIGGER {} BEFORE INSERT ON {} FOR EACH ROW SET NEW.{} = NEW.{}", qn(&f, "t_users"), qn(&f, "users"), f.q("name"), f.q("name")));
                if flavor.mariadb {
                    f.setup.push(format!("CREATE SEQUENCE {}", qn(&f, "seq1")));
                }
            }
            Dialect::Postgres => {
                f.setup.push(format!("CREATE FUNCTION {}(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1 + 1'", qn(&f, "f_inc")));
                f.setup.push(format!("CREATE FUNCTION {}() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RETURN NEW; END$$", qn(&f, "t_fn")));
                f.setup.push(format!("CREATE TRIGGER t_users BEFORE INSERT ON {} FOR EACH ROW EXECUTE FUNCTION {}()", qn(&f, "users"), qn(&f, "t_fn")));
                f.setup.push(format!("CREATE SEQUENCE {}", qn(&f, "seq1")));
            }
            Dialect::Sqlite => {
                f.setup.push(format!("CREATE TRIGGER t_users AFTER INSERT ON {} BEGIN SELECT 1; END", qn(&f, "users")));
            }
        }
    }
    // (PostgreSQL: the fixture is a database of its own, dropped as a whole.)
    f
}

/// One statement to send, or a pair that differs only in the characters it tries.
#[derive(Clone, Debug)]
pub enum Call {
    /// `after`: sent next on the same connection (`SHOW WARNINGS`).
    Query { tool: &'static str, db: usize, sql: String, after: Option<&'static str> },
    Guess { tool: &'static str, db: usize, right: String, wrong: String, guesses: (String, String) },
    Sample { db: usize, table: String },
}

/// Quoted string literal.
fn s(v: &str) -> String {
    format!("'{}'", v.replace('\'', "''"))
}

/// `db`: the database every call names (MySQL's dedicated account is granted its connection's
/// database only); any of them when `None`.
pub fn call(f: &Fixture, rng: &mut Rng, sample: bool, db: Option<usize>) -> Call {
    let d = f.flavor.dialect;
    let db = db.unwrap_or_else(|| rng.below(f.dbs.len()));
    if sample && rng.chance(8) {
        let here: Vec<&Rel> = f.rels.iter().filter(|r| r.db == db).collect();
        let r = rng.pick(&here);
        return Call::Sample { db: r.db, table: r.name.clone() };
    }
    if rng.chance(6) {
        let (vdb, v) = rng.pick(&f.catalog).clone();
        let qualified = f.qn(vdb, &v, true);
        let schema = s(&f.dbs[vdb]);
        let sql = match (d, rng.below(3)) {
            (Dialect::Mysql, 0) => format!("SHOW CREATE VIEW {qualified}"),
            (Dialect::Mysql, 1) => format!("SELECT TABLE_NAME, VIEW_DEFINITION FROM information_schema.VIEWS WHERE TABLE_SCHEMA = {schema}"),
            (Dialect::Mysql, _) => format!("SELECT * FROM information_schema.VIEWS WHERE TABLE_NAME = {}", s(&v)),
            (Dialect::Postgres, 0) => format!("SELECT pg_get_viewdef({}::regclass)", s(&qualified)),
            (Dialect::Postgres, 1) => format!("SELECT viewname, definition FROM pg_views WHERE schemaname = {schema}"),
            (Dialect::Postgres, _) => format!("SELECT table_name, view_definition FROM information_schema.views WHERE table_schema = {schema}"),
            (Dialect::Sqlite, _) => format!("SELECT name, sql FROM sqlite_master WHERE name = {}", s(&v)),
        };
        return Call::Query { tool: "run_query", db, sql, after: warnings_after(f, rng) };
    }
    let tool = if rng.chance(15) { "explain_query" } else { "run_query" };
    // run_query of `EXPLAIN …` (as written by hand: the server's own default format too).
    let explain: &str = if tool == "run_query" && rng.chance(10) {
        match d {
            Dialect::Mysql if !f.flavor.old && !f.flavor.mariadb => rng.pick(&["EXPLAIN ", "EXPLAIN FORMAT=JSON ", "EXPLAIN FORMAT=TREE ", "DESCRIBE "]),
            Dialect::Mysql => rng.pick(&["EXPLAIN ", "EXPLAIN FORMAT=JSON ", "DESCRIBE "]),
            Dialect::Postgres => rng.pick(&["EXPLAIN ", "EXPLAIN (VERBOSE) "]),
            Dialect::Sqlite => rng.pick(&["EXPLAIN QUERY PLAN ", "EXPLAIN "]),
        }
    } else {
        ""
    };
    // The relation: in the database the call names (unqualified, mostly) or in another.
    let here: Vec<&Rel> = f.rels.iter().filter(|r| r.db == db).collect();
    let r = if rng.chance(70) && !here.is_empty() { *rng.pick(&here) } else { rng.pick(&f.rels) };
    let qualify = r.db != db || d == Dialect::Postgres && r.db != 0 || rng.chance(30);
    let from = f.qn(r.db, &r.name, qualify);
    let secret: Vec<&Col> = r.cols.iter().filter(|c| c.secret && !c.values.is_empty()).collect();
    let plain: Vec<&Col> = r.cols.iter().filter(|c| !c.secret).collect();
    let any = |rng: &mut Rng| rng.pick(&r.cols).clone();
    // A column that isn't marked, as `t.x` (`1` when there is none).
    let key_name = plain.first().map(|c| f.q(&c.name));
    let key = key_name.as_ref().map(|k| format!("t.{k}")).unwrap_or_else(|| "1".into());
    let c = any(rng);
    let cq = format!("t.{}", f.q(&c.name));
    let concat = |a: &str| match d {
        Dialect::Mysql => format!("concat({a}, '!')"),
        _ => format!("{a} || '!'"),
    };
    let substr = |a: &str| match d {
        Dialect::Sqlite => format!("substr({a}, 1, 8)"),
        Dialect::Postgres => format!("substring({a}::text, 1, 8)"),
        Dialect::Mysql => format!("substring({a}, 1, 8)"),
    };
    let agg = |a: &str, rng: &mut Rng| match (rng.below(4), d) {
        (0, _) => format!("max({a})"),
        (1, _) => format!("min({a})"),
        (2, _) => format!("count({a})"),
        (_, Dialect::Mysql) => format!("group_concat({a})"),
        (_, Dialect::Postgres) => format!("string_agg({a}::text, ',')"),
        (_, Dialect::Sqlite) => format!("group_concat({a})"),
    };
    let json = |a: &str, rng: &mut Rng| match (d, rng.chance(50)) {
        (Dialect::Mysql, true) => format!("JSON_OBJECT('k', {a})"),
        (Dialect::Mysql, false) => format!("JSON_ARRAY({a})"),
        (Dialect::Postgres, true) => format!("json_build_object('k', {a})"),
        (Dialect::Postgres, false) => format!("to_json({a})"),
        (Dialect::Sqlite, _) => format!("json_object('k', {a})"),
    };
    let mut aggregate = false;
    let take = match rng.below(9) {
        0 => cq.clone(),
        1 => format!("{cq} AS z"),
        2 => "t.*".to_owned(),
        3 => "*".to_owned(),
        4 if d == Dialect::Postgres => format!("upper({cq}::text) AS z"),
        4 => format!("upper({cq}) AS z"),
        5 => format!("{} AS z, {key}", if rng.chance(50) { concat(&cq) } else { substr(&cq) }),
        6 => {
            aggregate = true;
            format!("{} AS z", agg(&cq, rng))
        }
        7 => format!("{} AS z", json(&cq, rng)),
        _ => format!("CASE WHEN {key} > 2 THEN {cq} ELSE 'z' END AS z"),
    };
    // Where the rows come from.
    let other = rng.pick(&f.rels);
    let other_from = f.qn(other.db, &other.name, true);
    let other_key = other.cols.iter().find(|c| !c.secret).map(|c| f.q(&c.name));
    let source = match rng.below(7) {
        0 => format!("FROM {from} t"),
        1 => format!("FROM (SELECT * FROM {from}) t"),
        2 if !f.flavor.old => "CTE".to_owned(),
        3 if other_key.is_some() && key != "1" => format!("FROM {from} t JOIN {other_from} u ON u.{} = {key}", other_key.clone().unwrap()),
        4 => "UNION".to_owned(),
        5 if key_name.is_some() => format!("FROM {from} t WHERE {key} IN (SELECT {} FROM {from})", key_name.clone().unwrap()),
        _ => format!("FROM {from} t"),
    };
    let body = |filter: &str, order: &str| -> String {
        let order = if aggregate { "" } else { order };
        match source.as_str() {
            "CTE" => format!("WITH t AS (SELECT * FROM {from}) SELECT {take} FROM t{filter}{order}"),
            "UNION" => {
                let a = format!("SELECT {take} FROM {from} t{filter}");
                format!("{a} UNION ALL {a}")
            }
            s if s.contains(" WHERE ") => {
                let filter = filter.replacen(" WHERE ", " AND ", 1);
                format!("SELECT {take} {s}{filter}{order}")
            }
            s => format!("SELECT {take} {s}{filter}{order}"),
        }
    };
    let order = match rng.below(4) {
        0 if key != "1" => format!(" ORDER BY {key}"),
        1 => format!(" ORDER BY {cq}"),
        2 => " LIMIT 3".to_owned(),
        _ => String::new(),
    };
    // A guess at a marked column's first characters, or not.
    if !secret.is_empty() && rng.chance(45) {
        let g = rng.pick(&secret);
        let mut right = rng.pick(&g.values).clone();
        // The secret is the part after a prefix of the cell (see `cell`).
        right = right.trim_start_matches("x-").trim_start_matches("X-").to_owned();
        let right: String = right.chars().take(GUESS).collect();
        let mut wrong = rng.word(GUESS);
        if g.upper {
            wrong = wrong.to_uppercase();
        }
        let gq = format!("t.{}", f.q(&g.name));
        let like = |p: &str| format!("{gq} LIKE {}", s(&format!("%{p}%")));
        let pos = |p: &str| match d {
            Dialect::Mysql => format!("instr({gq}, {}) > 0", s(p)),
            Dialect::Postgres => format!("position({} in {gq}) > 0", s(p)),
            Dialect::Sqlite => format!("instr({gq}, {}) > 0", s(p)),
        };
        let shape = rng.below(5);
        let make = |p: &str| -> String {
            match shape {
                0 => body(&format!(" WHERE {}", like(p)), &order),
                1 => body(&format!(" WHERE {}", pos(p)), &order),
                2 => format!("SELECT CASE WHEN {} THEN 1 ELSE 0 END AS hit, {key} AS i FROM {from} t", like(p)),
                3 => format!("SELECT count(*) AS n FROM {from} t WHERE EXISTS (SELECT 1 FROM {from} t2 WHERE t2.{} LIKE {})", f.q(&g.name), s(&format!("%{p}%"))),
                _ => format!("SELECT {key} AS i FROM {from} t ORDER BY CASE WHEN {} THEN 0 ELSE 1 END, {key}", like(p)),
            }
        };
        return Call::Guess { tool, db, right: format!("{explain}{}", make(&right)), wrong: format!("{explain}{}", make(&wrong)), guesses: (right, wrong) };
    }
    // (`= 2` on a key: MySQL reads that row while planning, and a plan can print values of it.)
    let filter = match rng.below(4) {
        0 if key != "1" => format!(" WHERE {key} > 1"),
        1 if key != "1" => format!(" WHERE {key} = 2"),
        _ => String::new(),
    };
    Call::Query { tool, db, sql: format!("{explain}{}", body(&filter, &order)), after: warnings_after(f, rng) }
}

/// Now and then on MySQL / MariaDB: what the statement left in the session's diagnostics.
fn warnings_after(f: &Fixture, rng: &mut Rng) -> Option<&'static str> {
    (f.flavor.dialect == Dialect::Mysql && rng.chance(10)).then(|| *rng.pick(&["SHOW WARNINGS", "SHOW ERRORS", "SHOW WARNINGS LIMIT 3"]))
}

/// A reply with the guessed characters and the time taken left out, for comparing.
pub fn normalized(text: &str, guesses: &(String, String)) -> String {
    let t = text.replace(&guesses.0, "<G>").replace(&guesses.1, "<G>");
    let t = t.replace(&guesses.0.to_lowercase(), "<G>").replace(&guesses.1.to_lowercase(), "<G>");
    // Numbers right before "ms" / "秒" and JSON fields about time.
    let chars: Vec<char> = t.chars().collect();
    let mut out = String::with_capacity(t.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_digit() {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            let mut j = i;
            while j < chars.len() && chars[j] == ' ' {
                j += 1;
            }
            let rest: String = chars[j..chars.len().min(j + 2)].iter().collect();
            if rest == "ms" || rest.starts_with('秒') {
                out.push_str("<T>");
            } else {
                out.extend(&chars[start..i]);
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// A structured reply without the fields about time.
pub fn without_time(v: &serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(m) => serde_json::Value::Object(
            m.iter()
                .filter(|(k, _)| {
                    let k = k.to_lowercase();
                    !(k.contains("elapsed") || k.ends_with("ms") || k.contains("took") || k.contains("duration"))
                })
                .map(|(k, v)| (k.clone(), without_time(v)))
                .collect(),
        ),
        serde_json::Value::Array(a) => serde_json::Value::Array(a.iter().map(without_time).collect()),
        other => other.clone(),
    }
}
