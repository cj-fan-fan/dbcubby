//! Making rows for one table: one *unit* per generated column, or per foreign key (its columns
//! are filled from one referenced row), each with its own seeded random stream.
//!
//! Uniqueness: every unique group (primary key, unique constraint / index) is covered by one
//! unit that *drives* it — its values never repeat, so the tuples cannot either. A driver
//! walks a keyed permutation of its distinct values ([`Compiled::nth`]), skipping values the
//! table already has; when it runs out the error says which column and why. A group whose
//! columns all have few values (an `order_items(order_id, product_id)` key) is driven
//! *jointly*: the walk is over the product of their values. Memory does not grow with the
//! rows generated: only the table's existing key values and the referenced keys are kept.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::gen::{Compiled, Gen, Locale};
use super::plan::Described;
use super::rng::{hash_str, mix, Perm, Rng};
use crate::edit::Param;
use crate::error::{DbError, DbResult};

/// What the user chose for a column.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnSpec {
    pub name: String,
    pub gen: Gen,
    /// Share of NULLs (nullable columns only).
    #[serde(default)]
    pub null_ratio: f64,
}

enum Source {
    Col(Box<Compiled>),
    /// Rows of the referenced columns.
    Fk(Arc<Vec<Vec<Param>>>),
    /// Preview only: the referenced table is generated in the same run.
    Placeholder(String),
}

struct Unit {
    /// Output positions this unit fills.
    outs: Vec<usize>,
    /// Column indexes in the table (for messages and existing values).
    cols: Vec<usize>,
    source: Source,
    null_ratio: f64,
    rng: Rng,
    mode: Mode,
    /// Sequence / unbounded drivers walk in order; finite ones through a permutation.
    key: u64,
}

#[derive(Clone)]
enum Mode {
    Free,
    Driver(usize),
    /// Member `i` of joint group `g`.
    Joint(usize, usize),
}

struct Walker {
    cap: u64,
    perm: Option<Perm>,
    pos: u64,
    existing: HashSet<String>,
    /// Columns (table indexes) whose existing values are compared.
    cols: Vec<usize>,
    what: String,
}

impl Walker {
    /// The next index whose value is new. `make` gives the value's key text.
    fn next(&mut self, mut make: impl FnMut(u64) -> String) -> DbResult<u64> {
        loop {
            if self.pos >= self.cap {
                return Err(DbError::query(tr!(
                    DATAGEN_WHAT_RAN_OUT_DISTINCT_VALUES,
                    what = self.what,
                    cap = crate::transfer::job::count(self.cap),
                    existing_note = if self.existing.is_empty() {
                        String::new()
                    } else {
                        tr!(
                            DATAGEN_EXISTING_ALREADY_TABLE,
                            existing = crate::transfer::job::count(self.existing.len() as u64)
                        )
                    }
                ))
                .with_hint(trs!(DATAGEN_WIDEN_COLUMNS_RANGE_PICK_ANOTHER)));
            }
            let k = match &self.perm {
                Some(p) => p.at(self.pos),
                None => self.pos,
            };
            self.pos += 1;
            if self.existing.is_empty() || !self.existing.contains(&make(k)) {
                return Ok(k);
            }
        }
    }
}

struct Joint {
    walker: Walker,
    /// Unit indexes and their capacities (mixed radix, last varies fastest).
    units: Vec<(usize, u64)>,
}

/// Makes the rows of one table.
pub struct RowMaker {
    units: Vec<Unit>,
    walkers: Vec<Walker>,
    joints: Vec<Joint>,
    /// Names of the inserted columns, in order.
    pub columns: Vec<String>,
    /// Table indexes of the inserted columns.
    pub column_index: Vec<usize>,
    pub notes: Vec<String>,
    rows_done: u64,
}

/// Seeds per table and column, from the run's seed.
pub fn unit_seed(seed: u64, table: &str, column: &str) -> u64 {
    mix(seed ^ hash_str(table).rotate_left(17) ^ hash_str(column))
}

impl RowMaker {
    /// `parents`: the referenced rows per foreign key index (missing: placeholder in previews,
    /// error otherwise). `preview`: placeholders allowed.
    pub fn new(
        d: &Described,
        specs: &[ColumnSpec],
        locale: Locale,
        seed: u64,
        rows: u64,
        parents: &HashMap<usize, Arc<Vec<Vec<Param>>>>,
        placeholders: &HashMap<usize, String>,
    ) -> DbResult<Self> {
        let n = d.columns.len();
        // The generator of every column: the user's, else the suggestion.
        let mut gens: Vec<Gen> = Vec::with_capacity(n);
        let mut nulls: Vec<f64> = Vec::with_capacity(n);
        for c in &d.columns {
            let spec = specs.iter().find(|s| s.name == c.name);
            let mut g = spec.map_or_else(|| c.suggested.clone(), |s| s.gen.clone());
            if c.generated {
                g = Gen::Skip;
            }
            let mut ratio = spec.map_or(c.suggested_null, |s| s.null_ratio);
            if !c.nullable || ratio.is_nan() {
                ratio = 0.0;
            }
            if matches!(g, Gen::Null) && !c.nullable {
                return Err(DbError::query(tr!(
                    DATAGEN_COLUMN_NAME_NOT_NULL_SO,
                    name = c.name
                )));
            }
            gens.push(g);
            nulls.push(ratio.clamp(0.0, 1.0));
        }
        // A foreign key with any column set to 外键 fills all its columns.
        let mut fk_of = vec![None::<usize>; n];
        for (fi, fk) in d.fks.iter().enumerate() {
            if fk.columns.iter().any(|&c| matches!(gens[c], Gen::Foreign)) {
                for &c in &fk.columns {
                    if fk_of[c].is_none() && !gens[c].omitted() {
                        fk_of[c] = Some(fi);
                        gens[c] = Gen::Foreign;
                    }
                }
            }
        }
        for (i, g) in gens.iter().enumerate() {
            if matches!(g, Gen::Foreign) && fk_of[i].is_none() {
                return Err(DbError::query(tr!(
                    DATAGEN_COLUMN_HAS_NO_FOREIGN_KEY,
                    column = d.columns[i].name
                )));
            }
        }

        let column_index: Vec<usize> = (0..n).filter(|&i| !gens[i].omitted()).collect();
        let out_of = |c: usize| column_index.iter().position(|&x| x == c);
        let mut maker = RowMaker {
            units: Vec::new(),
            walkers: Vec::new(),
            joints: Vec::new(),
            columns: column_index
                .iter()
                .map(|&i| d.columns[i].name.clone())
                .collect(),
            column_index: column_index.clone(),
            notes: Vec::new(),
            rows_done: 0,
        };
        let tname = &d.table.name;
        let mut done_fk = HashSet::new();
        for &c in &column_index {
            let col = &d.columns[c];
            if let Some(fi) = fk_of[c] {
                if !done_fk.insert(fi) {
                    continue;
                }
                let fk = &d.fks[fi];
                let cols: Vec<usize> = fk
                    .columns
                    .iter()
                    .copied()
                    .filter(|x| !gens[*x].omitted())
                    .collect();
                let nullable = cols.iter().all(|&x| d.columns[x].nullable);
                let ratio = if nullable { nulls[cols[0]] } else { 0.0 };
                let source = match (parents.get(&fi), placeholders.get(&fi)) {
                    (Some(p), _) if !p.is_empty() => Source::Fk(p.clone()),
                    (_, Some(text)) => Source::Placeholder(text.clone()),
                    _ if nullable => {
                        maker.notes.push(tr!(
                            DATAGEN_NAME_HAS_NO_DATA_YET,
                            name = fk.table.name,
                            columns = cols
                                .iter()
                                .map(|&x| d.columns[x].name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                        Source::Fk(Arc::new(Vec::new()))
                    }
                    _ => {
                        return Err(DbError::query(tr!(
                            DATAGEN_REFERENCED_TABLE_NAME_HAS_NO,
                            name = fk.table.name,
                            tname,
                            column = col.name
                        ))
                        .with_hint(trs!(DATAGEN_GENERATE_DATA_REFERENCED_TABLE_FIRST)));
                    }
                };
                let ratio = if matches!(&source, Source::Fk(p) if p.is_empty()) {
                    1.0
                } else {
                    ratio
                };
                let seed_u = unit_seed(seed, tname, &col.name);
                maker.units.push(Unit {
                    outs: cols.iter().filter_map(|&x| out_of(x)).collect(),
                    cols,
                    source,
                    null_ratio: ratio,
                    rng: Rng::new(seed_u),
                    mode: Mode::Free,
                    key: mix(seed_u.wrapping_add(1)),
                });
                continue;
            }
            let seed_u = unit_seed(seed, tname, &col.name);
            let compiled = Compiled::new(&gens[c], &col.target, locale, seed_u).map_err(|e| {
                DbError::query(tr!(
                    DATAGEN_COLUMN_NAME_MESSAGE,
                    name = col.name,
                    message = e.message
                ))
            })?;
            maker.units.push(Unit {
                outs: vec![out_of(c).unwrap_or(0)],
                cols: vec![c],
                source: Source::Col(Box::new(compiled)),
                null_ratio: if matches!(gens[c], Gen::Null) {
                    1.0
                } else {
                    nulls[c]
                },
                rng: Rng::new(seed_u),
                mode: Mode::Free,
                key: mix(seed_u.wrapping_add(1)),
            });
        }

        // Sequences never repeat whether or not a constraint asks.
        for u in 0..maker.units.len() {
            if let Source::Col(c) = &maker.units[u].source {
                if matches!(c.gen, Gen::Sequence { .. }) {
                    maker.make_driver(u, d, rows)?;
                }
            }
        }
        maker.plan_unique(d, &gens, rows)?;
        Ok(maker)
    }

    fn unit_of(&self, col: usize) -> Option<usize> {
        self.units.iter().position(|u| u.cols.contains(&col))
    }

    fn capacity(&self, u: usize) -> Option<u64> {
        match &self.units[u].source {
            Source::Col(c) => c.capacity(),
            Source::Fk(p) => Some(p.len() as u64),
            Source::Placeholder(_) => None,
        }
    }

    fn describe_unit(&self, d: &Described, u: usize) -> String {
        let names: Vec<&str> = self.units[u]
            .cols
            .iter()
            .map(|&c| d.columns[c].name.as_str())
            .collect();
        format!("{}.{}", d.table.name, names.join(", "))
    }

    fn make_driver(&mut self, u: usize, d: &Described, rows: u64) -> DbResult<()> {
        if matches!(self.units[u].mode, Mode::Driver(_)) {
            return Ok(());
        }
        let cap = self.capacity(u);
        let what = tr!(DATAGEN_UNIQUE_COLUMN_UNIT, unit = self.describe_unit(d, u));
        if let Some(cap) = cap {
            if cap < rows {
                return Err(DbError::query(tr!(
                    DATAGEN_WHAT_HAS_MOST_CAP_DISTINCT,
                    what,
                    cap = crate::transfer::job::count(cap),
                    rows = crate::transfer::job::count(rows)
                ))
                .with_hint(trs!(DATAGEN_WIDEN_COLUMNS_RANGE_PICK_ANOTHER)));
            }
        }
        let ordered = match &self.units[u].source {
            Source::Col(c) => matches!(c.gen, Gen::Sequence { .. }) || cap.is_none(),
            _ => false,
        };
        let cap = cap.unwrap_or(u64::MAX);
        let perm = (!ordered).then(|| Perm::new(cap, self.units[u].key));
        self.walkers.push(Walker {
            cap,
            perm,
            pos: 0,
            existing: HashSet::new(),
            cols: self.units[u].cols.clone(),
            what,
        });
        self.units[u].mode = Mode::Driver(self.walkers.len() - 1);
        Ok(())
    }

    fn plan_unique(&mut self, d: &Described, gens: &[Gen], rows: u64) -> DbResult<()> {
        for group in &d.unique_groups {
            // Skipped auto columns make every row unique by themselves.
            if group
                .iter()
                .any(|&c| gens[c].omitted() && d.columns[c].auto.is_some())
            {
                continue;
            }
            let units: Vec<usize> = {
                let mut v: Vec<usize> = group.iter().filter_map(|&c| self.unit_of(c)).collect();
                v.sort_unstable();
                v.dedup();
                v
            };
            if units.is_empty() {
                if rows > 1 {
                    let names: Vec<&str> =
                        group.iter().map(|&c| d.columns[c].name.as_str()).collect();
                    return Err(DbError::query(tr!(
                        DATAGEN_UNIQUE_COLUMNS_NAMES_ALL_USE,
                        names = names.join(", ")
                    )));
                }
                continue;
            }
            if units
                .iter()
                .any(|&u| matches!(self.units[u].mode, Mode::Driver(_)))
            {
                continue;
            }
            if units.len() == 1 {
                self.make_driver(units[0], d, rows)?;
                continue;
            }
            if let Some(&u) = units.iter().find(|&&u| self.capacity(u).is_none()) {
                self.make_driver(u, d, rows)?;
                continue;
            }
            if units
                .iter()
                .any(|&u| matches!(self.units[u].mode, Mode::Joint(..)))
            {
                // In another joint group already: let the biggest drive this one alone.
                let u = *units
                    .iter()
                    .max_by_key(|&&u| self.capacity(u))
                    .unwrap_or(&units[0]);
                self.make_driver(u, d, rows)?;
                continue;
            }
            let caps: Vec<(usize, u64)> = units
                .iter()
                .map(|&u| (u, self.capacity(u).unwrap_or(1).max(1)))
                .collect();
            let product = caps
                .iter()
                .fold(1u128, |a, (_, c)| a.saturating_mul(u128::from(*c)));
            let names: Vec<&str> = group.iter().map(|&c| d.columns[c].name.as_str()).collect();
            let what = tr!(
                DATAGEN_UNIQUE_KEY_NAME_NAMES,
                name = d.table.name,
                names = names.join(", ")
            );
            if product < u128::from(rows) {
                return Err(DbError::query(tr!(
                    DATAGEN_WHAT_HAS_MOST_COMBINATIONS_DISTINCT,
                    what,
                    combinations = crate::transfer::job::count(product.min(u128::from(u64::MAX)) as u64),
                    rows = crate::transfer::job::count(rows)
                ))
                .with_hint(trs!(DATAGEN_ADD_MORE_DATA_REFERENCED_TABLES)));
            }
            let cap = product.min(u128::from(u64::MAX)) as u64;
            let key = caps
                .iter()
                .fold(0x5eed, |a, (u, _)| mix(a ^ self.units[*u].key));
            let g = self.joints.len();
            self.joints.push(Joint {
                walker: Walker {
                    cap,
                    perm: Some(Perm::new(cap, key)),
                    pos: 0,
                    existing: HashSet::new(),
                    cols: caps
                        .iter()
                        .flat_map(|(u, _)| self.units[*u].cols.clone())
                        .collect(),
                    what,
                },
                units: caps.clone(),
            });
            for (i, (u, _)) in caps.iter().enumerate() {
                self.units[*u].mode = Mode::Joint(g, i);
            }
        }
        Ok(())
    }

    /// Column sets whose existing values must be read before generating (unique drivers).
    pub fn existing_wanted(&self) -> Vec<Vec<usize>> {
        self.walkers
            .iter()
            .chain(self.joints.iter().map(|j| &j.walker))
            .map(|w| w.cols.clone())
            .collect()
    }

    /// Existing values (text of the columns joined by `\u{1f}`) of a set from
    /// [`existing_wanted`](Self::existing_wanted).
    pub fn set_existing(&mut self, cols: &[usize], values: HashSet<String>) {
        for w in self
            .walkers
            .iter_mut()
            .chain(self.joints.iter_mut().map(|j| &mut j.walker))
        {
            if w.cols == cols {
                w.existing = values;
                return;
            }
        }
    }

    /// Sequences without a start: (column index, unit) to start after the column's largest value.
    pub fn sequences_wanted(&self) -> Vec<usize> {
        self.units
            .iter()
            .filter(|u| matches!(&u.source, Source::Col(c) if matches!(c.gen, Gen::Sequence { start: None, .. })))
            .map(|u| u.cols[0])
            .collect()
    }

    pub fn set_sequence_start(&mut self, col: usize, start: i64) {
        for u in &mut self.units {
            if u.cols == [col] {
                if let Source::Col(c) = &u.source {
                    if let Gen::Sequence { step, .. } = c.gen {
                        let target = c.target().clone();
                        let locale = c.locale();
                        if let Ok(new) = Compiled::new(
                            &Gen::Sequence {
                                start: Some(start),
                                step,
                            },
                            &target,
                            locale,
                            0,
                        ) {
                            u.source = Source::Col(Box::new(new));
                        }
                    }
                }
            }
        }
    }

    /// The next row (one value per inserted column).
    pub fn next_row(&mut self) -> DbResult<Vec<Param>> {
        let mut row = vec![Param::Null; self.columns.len()];
        // Joint groups first: one index per group, split into the members' indexes.
        let mut joint_k: Vec<Vec<u64>> = Vec::with_capacity(self.joints.len());
        for g in 0..self.joints.len() {
            let units = self.joints[g].units.clone();
            let (units_ref, joints) = (&mut self.units, &mut self.joints);
            let k = joints[g].walker.next(|k| {
                let parts = split(k, &units);
                units
                    .iter()
                    .zip(parts)
                    .map(|((u, _), ki)| key_text(&unit_value(&mut units_ref[*u], Some(ki))))
                    .collect::<Vec<_>>()
                    .join("\u{1f}")
            })?;
            joint_k.push(split(k, &units));
        }
        for u in 0..self.units.len() {
            let unit = &mut self.units[u];
            let null = unit.null_ratio > 0.0 && unit.rng.chance(unit.null_ratio);
            let values = if null {
                vec![Param::Null; unit.outs.len()]
            } else {
                match unit.mode.clone() {
                    Mode::Free => unit_value(unit, None),
                    Mode::Driver(w) => {
                        let walker = &mut self.walkers[w];
                        let k = walker.next(|k| key_text(&unit_value(unit, Some(k))))?;
                        unit_value(unit, Some(k))
                    }
                    Mode::Joint(g, i) => unit_value(unit, Some(joint_k[g][i])),
                }
            };
            for (o, v) in unit.outs.iter().zip(values) {
                row[*o] = v;
            }
        }
        self.rows_done += 1;
        Ok(row)
    }
}

/// Mixed radix: index → one index per member (last member varies fastest).
fn split(mut k: u64, units: &[(usize, u64)]) -> Vec<u64> {
    let mut out = vec![0; units.len()];
    for (i, (_, cap)) in units.iter().enumerate().rev() {
        out[i] = k % cap;
        k /= cap;
    }
    out
}

fn unit_value(unit: &mut Unit, k: Option<u64>) -> Vec<Param> {
    match &unit.source {
        Source::Col(c) => vec![match k {
            Some(k) => c.nth(k, &mut unit.rng),
            None => c.random(&mut unit.rng),
        }],
        Source::Fk(p) => {
            if p.is_empty() {
                return vec![Param::Null; unit.outs.len()];
            }
            let i = match k {
                Some(k) => k as usize % p.len(),
                None => unit.rng.below(p.len() as u64) as usize,
            };
            p[i].clone()
        }
        Source::Placeholder(t) => vec![Param::Text(t.clone()); unit.outs.len()],
    }
}

/// Text of values as the database prints them, joined, for comparing with existing rows.
pub fn key_text(values: &[Param]) -> String {
    values
        .iter()
        .map(|v| match v {
            Param::Null => "\u{0}".to_owned(),
            Param::Double(f) => {
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    format!("{}", *f as i64)
                } else {
                    f.to_string()
                }
            }
            p => p.as_text().unwrap_or_default(),
        })
        .collect::<Vec<_>>()
        .join("\u{1f}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datagen::gen::{Kind, Target};
    use crate::datagen::plan::{ColumnPlan, Fk};
    use crate::design::model::TableDesign;
    use crate::drivers::TableRef;

    fn column(name: &str, kind: Kind, nullable: bool) -> ColumnPlan {
        ColumnPlan {
            name: name.into(),
            type_text: String::new(),
            nullable,
            target: Target {
                kind,
                ..Default::default()
            },
            primary_key: false,
            unique: false,
            references: None,
            auto: None,
            generated: false,
            default: None,
            values: vec![],
            check: None,
            suggested: Gen::Text { min: 3, max: 10 },
            suggested_null: 0.0,
        }
    }

    fn table(columns: Vec<ColumnPlan>, unique_groups: Vec<Vec<usize>>, fks: Vec<Fk>) -> Described {
        Described {
            table: TableRef {
                database: "main".into(),
                schema: None,
                name: "t".into(),
            },
            design: TableDesign::default(),
            checks: vec![Default::default(); columns.len()],
            columns,
            unique_groups,
            fks,
            rows: Some(0),
        }
    }

    fn spec(name: &str, gen: Gen) -> ColumnSpec {
        ColumnSpec {
            name: name.into(),
            gen,
            null_ratio: 0.0,
        }
    }

    fn texts(row: &[Param]) -> Vec<String> {
        row.iter()
            .map(|p| p.as_text().unwrap_or_else(|| "NULL".into()))
            .collect()
    }

    #[test]
    fn same_seed_same_rows_and_unique_columns_do_not_repeat() {
        let d = table(
            vec![
                column("id", Kind::Integer, false),
                column("email", Kind::String, false),
                column("score", Kind::Integer, false),
            ],
            vec![vec![0], vec![1], vec![2]],
            vec![],
        );
        let specs = vec![
            spec(
                "id",
                Gen::Sequence {
                    start: Some(1),
                    step: 1,
                },
            ),
            spec("email", Gen::Email),
            spec("score", Gen::Int { min: 1, max: 5000 }),
        ];
        let make = |seed| {
            let mut m = RowMaker::new(
                &d,
                &specs,
                Locale::Zh,
                seed,
                5000,
                &HashMap::new(),
                &HashMap::new(),
            )
            .unwrap();
            (0..5000)
                .map(|_| texts(&m.next_row().unwrap()))
                .collect::<Vec<_>>()
        };
        let a = make(1);
        assert_eq!(a, make(1));
        assert_ne!(a, make(2));
        for c in 0..3 {
            let set: HashSet<&String> = a.iter().map(|r| &r[c]).collect();
            assert_eq!(set.len(), 5000, "column {c}");
        }
        assert_eq!(a[0][0], "1");
        assert_eq!(a[4999][0], "5000");
        // Every value of 1..=5000 used once, in a shuffled order.
        assert_ne!(a[0][2], "1");
    }

    #[test]
    fn too_few_values_is_a_clear_error() {
        let d = table(
            vec![column("code", Kind::Integer, false)],
            vec![vec![0]],
            vec![],
        );
        let e = RowMaker::new(
            &d,
            &[spec("code", Gen::Int { min: 1, max: 10 })],
            Locale::Zh,
            1,
            11,
            &HashMap::new(),
            &HashMap::new(),
        )
        .err()
        .unwrap();
        assert!(
            e.message.contains("最多只有 10 个不同的值"),
            "{}",
            e.message
        );
        // Existing values count: 10 possible, 4 taken, 7 wanted.
        let mut m = RowMaker::new(
            &d,
            &[spec("code", Gen::Int { min: 1, max: 10 })],
            Locale::Zh,
            1,
            7,
            &HashMap::new(),
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(m.existing_wanted(), vec![vec![0]]);
        m.set_existing(
            &[0],
            ["1", "2", "3", "4"].iter().map(|s| s.to_string()).collect(),
        );
        let got: Vec<String> = (0..6)
            .map(|_| texts(&m.next_row().unwrap())[0].clone())
            .collect();
        assert!(got.iter().all(|v| v.parse::<i64>().unwrap() > 4), "{got:?}");
        let e = m.next_row().err().unwrap();
        assert!(
            e.message.contains("用完了") && e.message.contains("已经有 4 个"),
            "{}",
            e.message
        );
    }

    #[test]
    fn foreign_keys_and_joint_keys() {
        // order_items(order_id, product_id) primary key, both foreign keys.
        let d = table(
            vec![
                column("order_id", Kind::Integer, false),
                column("product_id", Kind::Integer, false),
                column("qty", Kind::Integer, true),
            ],
            vec![vec![0, 1]],
            vec![
                Fk {
                    columns: vec![0],
                    table: TableRef {
                        database: "main".into(),
                        schema: None,
                        name: "orders".into(),
                    },
                    ref_columns: vec!["id".into()],
                },
                Fk {
                    columns: vec![1],
                    table: TableRef {
                        database: "main".into(),
                        schema: None,
                        name: "products".into(),
                    },
                    ref_columns: vec!["id".into()],
                },
            ],
        );
        let orders: Vec<Vec<Param>> = (1..=30).map(|i| vec![Param::Int(i)]).collect();
        let products: Vec<Vec<Param>> = (100..110).map(|i| vec![Param::Int(i)]).collect();
        let parents = HashMap::from([(0, Arc::new(orders)), (1, Arc::new(products))]);
        let specs = vec![
            spec("order_id", Gen::Foreign),
            spec("product_id", Gen::Foreign),
            ColumnSpec {
                name: "qty".into(),
                gen: Gen::Int { min: 1, max: 9 },
                null_ratio: 0.5,
            },
        ];
        let mut m =
            RowMaker::new(&d, &specs, Locale::Zh, 3, 300, &parents, &HashMap::new()).unwrap();
        let rows: Vec<Vec<String>> = (0..300).map(|_| texts(&m.next_row().unwrap())).collect();
        let pairs: HashSet<(String, String)> =
            rows.iter().map(|r| (r[0].clone(), r[1].clone())).collect();
        assert_eq!(pairs.len(), 300);
        assert!(rows
            .iter()
            .all(|r| (1..=30).contains(&r[0].parse::<i64>().unwrap())));
        assert!(rows
            .iter()
            .all(|r| (100..110).contains(&r[1].parse::<i64>().unwrap())));
        let nulls = rows.iter().filter(|r| r[2] == "NULL").count();
        assert!((100..200).contains(&nulls), "{nulls}");
        // 301 rows cannot be made from 30 × 10 pairs.
        let e = RowMaker::new(&d, &specs, Locale::Zh, 3, 301, &parents, &HashMap::new())
            .err()
            .unwrap();
        assert!(e.message.contains("300 种不同的组合"), "{}", e.message);
        // No referenced rows: a clear error.
        let e = RowMaker::new(
            &d,
            &specs,
            Locale::Zh,
            3,
            1,
            &HashMap::new(),
            &HashMap::new(),
        )
        .err()
        .unwrap();
        assert!(e.message.contains("没有数据"), "{}", e.message);
    }

    #[test]
    fn skipped_and_default_columns_are_left_out() {
        let mut id = column("id", Kind::Integer, false);
        id.auto = Some("自增".into());
        let d = table(
            vec![
                id,
                column("name", Kind::String, false),
                column("note", Kind::String, true),
            ],
            vec![vec![0]],
            vec![],
        );
        let mut m = RowMaker::new(
            &d,
            &[
                spec("id", Gen::Skip),
                spec("name", Gen::Name),
                spec("note", Gen::Default),
            ],
            Locale::En,
            1,
            10,
            &HashMap::new(),
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(m.columns, vec!["name".to_string()]);
        assert_eq!(m.next_row().unwrap().len(), 1);
        assert!(m.existing_wanted().is_empty());
    }
}
