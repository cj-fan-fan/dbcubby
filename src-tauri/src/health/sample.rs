//! plaintext_password and personal_data: columns picked by name, a few hundred values each,
//! judged in memory. The values are wiped as soon as they are judged; findings carry only
//! table, column and counts.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;

use zeroize::Zeroizing;

use super::classify::{self, HashVerdict, Pii};
use super::model::{Finding, Level, Target};
use super::{pg, sql_lit, Out, Session, MAX_SAMPLED_COLUMNS, MAX_SAMPLED_TABLES, SAMPLE_CHARS, SAMPLE_VALUES};
use crate::drivers::{quote_ident, DbKind};
use crate::error::DbError;
use crate::value::Cell;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cand {
    Password,
    Pii(Pii),
}

/// The candidate kind of a column, from its name and type.
pub fn candidate(name: &str, data_type: &str) -> Option<Cand> {
    if classify::password_column(name, data_type) {
        return Some(Cand::Password);
    }
    classify::pii_column(name, data_type).map(Cand::Pii)
}

/// Loose name filter for the catalog queries (the exact choice is [`candidate`]).
pub const NAME_HINT: &str = "(pass|pw|phone|mobile|tel|cell|msisdn|card|ssn|ident|national|id_?n|idn|id_?card|idcard|citizen|iban|pan|account|密码|手机|电话|身份证|卡号)";

/// One column to sample.
#[derive(Debug, Clone)]
pub struct Column {
    pub schema: Option<String>,
    pub table: String,
    pub column: String,
    pub cand: Cand,
    pub rows: i64,
}

/// Judges sampled values. `exposed`: the table can be read by anyone (Supabase anon). `cut`:
/// only part of the rows was read (the LIMIT was reached, or TABLESAMPLE) — said in the evidence.
pub fn judge(c: &Column, values: &[Zeroizing<String>], exposed: bool, cut: bool) -> Option<Finding> {
    judge_all(c, values, exposed).map(|f| if cut { f.fact("cut", true) } else { f })
}

fn judge_all(c: &Column, values: &[Zeroizing<String>], exposed: bool) -> Option<Finding> {
    let target = Target { schema: c.schema.clone(), table: Some(c.table.clone()), column: Some(c.column.clone()), ..Default::default() };
    match c.cand {
        Cand::Password => {
            let (mut plain, mut weak, mut sampled) = (0u64, 0u64, 0u64);
            for v in values {
                match classify::password_hash(v) {
                    HashVerdict::Skip => {}
                    HashVerdict::Hash => sampled += 1,
                    HashVerdict::WeakHash => {
                        sampled += 1;
                        weak += 1;
                    }
                    HashVerdict::Plain => {
                        sampled += 1;
                        plain += 1;
                    }
                }
            }
            if plain > 0 {
                Some(Finding::new("plaintext_password", Level::Danger, target).fact("sampled", sampled).fact("plain", plain))
            } else if weak > 0 {
                Some(Finding::new("plaintext_password", Level::Warn, target).fact("sampled", sampled).fact("weak", weak))
            } else {
                None
            }
        }
        Cand::Pii(kind) => {
            let non_empty: Vec<&Zeroizing<String>> = values.iter().filter(|v| !v.trim().is_empty()).collect();
            let hits: Vec<&str> = non_empty.iter().map(|v| v.as_str()).filter(|v| classify::pii_value(kind, v)).collect();
            // A phone-named column whose matching values are all Unix times holds times.
            let matched = if kind == Pii::Phone && classify::all_timestamps(hits.iter().copied()) { 0 } else { hits.len() };
            if !classify::pii_reported(matched, non_empty.len()) {
                return None;
            }
            let kind_code = match kind {
                Pii::Phone => "phone",
                Pii::IdNumber => "id_number",
                Pii::BankCard => "bank_card",
            };
            let mut f = Finding::new("personal_data", if exposed { Level::Danger } else { Level::Warn }, target)
                .fact("kind", kind_code)
                .fact("sampled", non_empty.len())
                .fact("matched", matched);
            if exposed {
                f = f.fact("public", true);
            }
            Some(f)
        }
    }
}

/// How many candidate columns there were, per check, before the per-run limits, and the ones
/// the limits left out (listed as not looked at, so the rest can show as fixed).
#[derive(Debug, Clone, Default)]
pub struct Totals {
    pub password: usize,
    pub pii: usize,
    pub skipped: Vec<Column>,
}

impl Totals {
    fn of(&self, password: bool) -> usize {
        if password {
            self.password
        } else {
            self.pii
        }
    }
}

/// Keeps the first columns within the per-run limits; returns them and how many there were.
pub fn cap(cols: Vec<Column>) -> (Vec<Column>, Totals) {
    let mut totals = Totals {
        password: cols.iter().filter(|c| c.cand == Cand::Password).count(),
        pii: cols.iter().filter(|c| c.cand != Cand::Password).count(),
        skipped: Vec::new(),
    };
    let mut tables: Vec<(Option<String>, String)> = Vec::new();
    let mut kept = Vec::new();
    for c in cols {
        let key = (c.schema.clone(), c.table.clone());
        let fits = tables.contains(&key) || tables.len() < MAX_SAMPLED_TABLES;
        if fits && !tables.contains(&key) {
            tables.push(key);
        }
        if fits && kept.len() < MAX_SAMPLED_COLUMNS {
            kept.push(c);
        } else {
            totals.skipped.push(c);
        }
    }
    (kept, totals)
}

/// What sampling couldn't do, for [`report`].
#[derive(Debug, Default)]
pub struct Missed {
    /// Columns whose sampling failed (locked, timed out, no permission).
    pub columns: Vec<(Column, DbError)>,
    /// Tables / collections that couldn't even be looked at for candidate columns.
    pub tables: Vec<(Target, DbError)>,
    /// The list of candidates (or of tables) was cut short by a limit.
    pub capped: bool,
}

/// Places in the unseen list at most; past it the `unseenMore` note says the list is cut.
const MAX_UNSEEN: usize = 200;

/// Reports the sampled results: per check, findings, how many columns of how many, and what
/// wasn't looked at (never "OK", and nothing there counts as "fixed" next time).
pub fn report(out: &mut Out, findings: Vec<Finding>, sampled: &[Column], totals: Totals, missed: &Missed) {
    for (check, is) in [("plaintext_password", true), ("personal_data", false)] {
        let mine = |c: &Column| (c.cand == Cand::Password) == is;
        let done = sampled.iter().filter(|c| mine(c)).count() as u64;
        let bad: Vec<&(Column, DbError)> = missed.columns.iter().filter(|(c, _)| mine(c)).collect();
        let total = totals.of(is) as u64;
        let fs: Vec<Finding> = findings.iter().filter(|f| f.check == check).cloned().collect();
        // Nothing sampled and something failed: not checked (with the first reason).
        let first_err = bad.first().map(|(_, e)| e).or_else(|| missed.tables.first().map(|(_, e)| e));
        if done == 0 && (!bad.is_empty() || (total == 0 && !missed.tables.is_empty())) {
            if let Some(e) = first_err {
                out.failed(check, e);
            }
            continue;
        }
        let r = out.found(check, fs, Some(done), Some(total.max(done)));
        let place = |c: &Column| Target { schema: c.schema.clone(), table: Some(c.table.clone()), column: Some(c.column.clone()), ..Default::default() };
        let skipped: Vec<&Column> = totals.skipped.iter().filter(|c| mine(c)).collect();
        if !bad.is_empty() || !missed.tables.is_empty() {
            r.notes.push("partial".to_owned());
            r.facts.insert("failed".into(), (bad.len() + missed.tables.len()).into());
        }
        // Not looked at: failed columns, tables that couldn't be read, and the columns over the
        // limits — each listed (up to 200), so everything else this run read counts as seen.
        let unseen = bad.iter().map(|(c, _)| place(c)).chain(missed.tables.iter().map(|(t, _)| t.clone())).chain(skipped.iter().map(|c| place(c)));
        let mut listed_all = true;
        for t in unseen {
            if r.unseen.len() >= MAX_UNSEEN {
                r.notes.push("unseenMore".to_owned());
                listed_all = false;
                break;
            }
            r.unseen.push(t);
        }
        if total > done + bad.len() as u64 || missed.capped {
            r.notes.push("capped".to_owned());
            // Every place left out is in `unseen` (none past the list or the catalog's own cut).
            if listed_all && !missed.capped && total == done + (bad.len() + skipped.len()) as u64 {
                r.notes.push("unseenListed".to_owned());
            }
        }
    }
}

fn cell_text(c: Option<&Cell>) -> Option<Zeroizing<String>> {
    match c {
        Some(Cell::Text(s)) => Some(Zeroizing::new(s.clone())),
        _ => None,
    }
}

/// PostgreSQL / MySQL: candidates from the catalog, then one statement per column (a table's
/// columns in one read-only transaction).
pub async fn run(s: &mut Session<'_>) -> Result<Out, DbError> {
    match s.ctx.kind() {
        DbKind::Postgres | DbKind::Mysql => {}
        DbKind::Sqlite => return super::sqlite::sample(s).await,
        DbKind::Mongodb => return super::mongo::sample(s).await,
        DbKind::Redis => return Ok(Out::default()),
    }
    let kind = s.ctx.kind();
    let rows = if kind == DbKind::Postgres {
        let sql = format!(
            "SELECT n.nspname, c.relname, a.attname, format_type(a.atttypid, a.atttypmod), greatest(c.reltuples, 0)::bigint
             FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE c.relkind IN ('r','p') AND NOT c.relispartition AND a.attnum > 0 AND NOT a.attisdropped AND {}
               AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e')
               AND a.attname ~* {}
             ORDER BY 1, 2, a.attnum LIMIT 5000",
            pg::user_schemas(&s.ctx, "n"),
            sql_lit(DbKind::Postgres, NAME_HINT)
        );
        pg::ro1(s, sql).await?
    } else {
        let db = sql_lit(DbKind::Mysql, &s.ctx.database);
        let sql = format!(
            "SELECT c.TABLE_SCHEMA, c.TABLE_NAME, c.COLUMN_NAME, c.COLUMN_TYPE, IFNULL(t.TABLE_ROWS, 0)
             FROM information_schema.COLUMNS c JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME
             WHERE c.TABLE_SCHEMA = {db} AND t.TABLE_TYPE = 'BASE TABLE' AND LOWER(c.COLUMN_NAME) REGEXP {}
             ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION LIMIT 5000",
            sql_lit(DbKind::Mysql, NAME_HINT)
        );
        super::mysql::ro1(s, sql).await?
    };
    let cols: Vec<Column> = rows
        .iter()
        .filter_map(|r| {
            let (schema, table, column, ty) = (pg::t(r, 0), pg::t(r, 1), pg::t(r, 2), pg::t(r, 3));
            candidate(&column, &ty).map(|cand| Column {
                schema: Some(schema),
                table,
                column,
                cand,
                rows: pg::n(r, 4),
            })
        })
        .collect();
    // The candidate list itself stops at 5000 columns: more than that is cut.
    let catalog_capped = rows.len() >= 5000;
    let (cols, totals) = cap(cols);
    let mut by_table: BTreeMap<(Option<String>, String), Vec<Column>> = BTreeMap::new();
    for c in cols {
        by_table.entry((c.schema.clone(), c.table.clone())).or_default().push(c);
    }
    let mut findings = Vec::new();
    let mut sampled = Vec::new();
    let mut missed = Missed { capped: catalog_capped, ..Missed::default() };
    let tables = by_table.len();
    for (i, ((schema, table), cols)) in by_table.into_iter().enumerate() {
        s.part(i + 1, tables);
        let schema_name = schema.clone().unwrap_or_default();
        let exposed = s.ctx.anon_readable.contains(&(schema_name.clone(), table.clone()));
        let stmts: Vec<String> = cols.iter().map(|c| sample_sql(kind, &schema_name, &table, &c.column, c.rows)).collect();
        let res = if kind == DbKind::Postgres {
            let conn = s.conn().await?;
            let rel = conn.relational()?.clone();
            pg::ro(rel.as_ref(), &stmts).await
        } else {
            super::mysql::ro(s, &stmts).await
        };
        match res {
            Ok(sets) => {
                for (c, rows) in cols.into_iter().zip(sets) {
                    let values: Vec<Zeroizing<String>> = rows.iter().filter_map(|r| cell_text(r.first())).collect();
                    // Every row with a value was read unless the LIMIT was reached or PostgreSQL sampled pages.
                    let cut = values.len() >= SAMPLE_VALUES || (kind == DbKind::Postgres && c.rows > 50_000);
                    if let Some(f) = judge(&c, &values, exposed, cut) {
                        findings.push(f);
                    }
                    drop(values);
                    sampled.push(c);
                }
            }
            Err(e) => {
                if e.kind == crate::error::ErrorKind::Connection {
                    return Err(e);
                }
                for c in cols {
                    missed.columns.push((c, e.clone()));
                }
            }
        }
    }
    let mut out = Out::default();
    report(&mut out, findings, &sampled, totals, &missed);
    Ok(out)
}

/// The sampling statement of one column.
pub fn sample_sql(kind: DbKind, schema: &str, table: &str, column: &str, rows: i64) -> String {
    match kind {
        DbKind::Postgres => {
            let from = format!("{}.{}", quote_ident(schema, '"'), quote_ident(table, '"'));
            let col = quote_ident(column, '"');
            let sample = if rows > 50_000 {
                let pct = (3000.0 / rows as f64 * 100.0).clamp(0.0001, 100.0);
                format!(" TABLESAMPLE SYSTEM ({pct:.4})")
            } else {
                String::new()
            };
            format!("SELECT left({col}::text, {SAMPLE_CHARS}) FROM {from}{sample} WHERE {col} IS NOT NULL LIMIT {SAMPLE_VALUES}")
        }
        DbKind::Mysql => {
            let from = format!("{}.{}", quote_ident(schema, '`'), quote_ident(table, '`'));
            let col = quote_ident(column, '`');
            format!("SELECT LEFT(CAST({col} AS CHAR), {SAMPLE_CHARS}) FROM {from} WHERE {col} IS NOT NULL LIMIT {SAMPLE_VALUES}")
        }
        _ => {
            let col = quote_ident(column, '"');
            format!("SELECT substr(CAST({col} AS TEXT), 1, {SAMPLE_CHARS}) FROM {} WHERE {col} IS NOT NULL LIMIT {SAMPLE_VALUES}", quote_ident(table, '"'))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn col(name: &str, cand: Cand) -> Column {
        Column { schema: Some("public".into()), table: "users".into(), column: name.into(), cand, rows: 10 }
    }

    fn z(v: &[&str]) -> Vec<Zeroizing<String>> {
        v.iter().map(|s| Zeroizing::new((*s).to_owned())).collect()
    }

    #[test]
    fn passwords() {
        let bcrypt = "$2b$10$N9qo8uLOickgx2ZMRZoMyeIjZAgcfl7p92ldGxad68LJZdL17lhWy";
        assert!(judge(&col("password", Cand::Password), &z(&[bcrypt, bcrypt, ""]), false, false).is_none());
        let f = judge(&col("password", Cand::Password), &z(&[bcrypt, "hunter2"]), false, false).unwrap();
        assert_eq!(f.level, Level::Danger);
        assert_eq!(f.facts["plain"], 1);
        assert_eq!(f.facts["sampled"], 2);
        let f = judge(&col("password", Cand::Password), &z(&["5f4dcc3b5aa765d61d8327deb882cf99"]), false, false).unwrap();
        assert_eq!(f.level, Level::Warn);
        let text = serde_json::to_string(&f).unwrap();
        assert!(!text.contains("5f4dcc"), "no value in a finding");
    }

    #[test]
    fn personal_data() {
        let phones = z(&["13800138000", "13900139000", "+1 415 555 2671", "13700137000", "13600136000", "13500135000"]);
        let f = judge(&col("phone", Cand::Pii(Pii::Phone)), &phones, false, false).unwrap();
        assert_eq!(f.facts["matched"], 6);
        assert_eq!(f.level, Level::Warn);
        assert_eq!(judge(&col("phone", Cand::Pii(Pii::Phone)), &phones, true, false).unwrap().level, Level::Danger);
        let codes = z(&["P-10023", "P-10024", "SKU-88", "SKU-89", "A1", "B2", "C3"]);
        assert!(judge(&col("phone", Cand::Pii(Pii::Phone)), &codes, false, false).is_none());
        // "Only part of the rows" only when the sample was cut.
        let f = judge(&col("password", Cand::Password), &z(&["hunter2"]), false, false).unwrap();
        assert!(!f.facts.contains_key("cut"));
        let f = judge(&col("password", Cand::Password), &z(&["hunter2"]), false, true).unwrap();
        assert_eq!(f.facts.get("cut"), Some(&serde_json::json!(true)));
        let text = serde_json::to_string(&f).unwrap();
        assert!(!text.contains("138001"));
    }

    #[test]
    fn statements() {
        assert_eq!(
            sample_sql(DbKind::Postgres, "public", "users", "pass\"word", 10),
            "SELECT left(\"pass\"\"word\"::text, 200) FROM \"public\".\"users\" WHERE \"pass\"\"word\" IS NOT NULL LIMIT 200"
        );
        assert!(sample_sql(DbKind::Postgres, "s", "t", "c", 1_000_000).contains("TABLESAMPLE SYSTEM (0.3000)"));
        assert!(sample_sql(DbKind::Mysql, "db", "t", "c", 1).starts_with("SELECT LEFT(CAST(`c` AS CHAR), 200) FROM `db`.`t`"));
    }

    #[test]
    fn caps() {
        let cols: Vec<Column> = (0..300).map(|i| Column { schema: None, table: format!("t{}", i / 2), column: "phone".into(), cand: Cand::Pii(Pii::Phone), rows: 0 }).collect();
        let (kept, totals) = cap(cols);
        assert_eq!((totals.password, totals.pii), (0, 300));
        assert_eq!(kept.len(), MAX_SAMPLED_COLUMNS);
        // What the limits left out is kept, to be listed as not looked at.
        assert_eq!(kept.len() + totals.skipped.len(), 300);
    }
}
