//! The comparison of one table: both sides arrive sorted by the row key (each database sorts
//! its own rows, see [`super::value::order_expr`]); one pass walks them together like the
//! merge step of merge sort. Memory holds one batch per side, whatever the table's size.
//!
//! Each side's keys must come strictly increasing in the comparator's order. If a database
//! sorted differently (an unusual collation, duplicate keys), the table stops with an error
//! rather than reporting rows that are not really missing.

use std::cmp::Ordering;

use serde::Serialize;

use super::value::{key_val, keys_cmp, same, Cat, CompareOpts, KeyMode, KeyVal};
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::value::RawValue;

pub type Row = Vec<RawValue>;

/// One side's rows, in key order.
#[allow(async_fn_in_trait)] // only used with concrete types inside the app
pub trait Rows {
    async fn next_row(&mut self) -> DbResult<Option<Row>>;
}

/// How rows of one table are laid out and compared.
pub struct Layout<'a> {
    pub kind: DbKind,
    pub cats: &'a [Cat],
    pub modes: &'a [KeyMode],
    /// Columns `0..key_n` are the key.
    pub key_n: usize,
    /// Compared non-key columns (indexes into the row).
    pub compared: &'a [usize],
    pub opts: CompareOpts,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    OnlySource(Row),
    OnlyTarget(Row),
    /// Same key, some compared columns differ (their row indexes).
    Different {
        src: Row,
        tgt: Row,
        cols: Vec<u16>,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub only_source: u64,
    pub only_target: u64,
    pub different: u64,
    pub same: u64,
    pub source_rows: u64,
    pub target_rows: u64,
}

impl Counts {
    pub fn diffs(&self) -> u64 {
        self.only_source + self.only_target + self.different
    }
}

/// Where the merge reports to.
#[allow(async_fn_in_trait)]
pub trait Sink {
    async fn found(&mut self, f: Found) -> DbResult<()>;
    /// Called every few thousand rows: progress, and the place to stop (return an error).
    async fn tick(&mut self, c: &Counts) -> DbResult<()>;
}

const TICK_EVERY: u64 = 4096;

struct Side<R> {
    rows: R,
    cur: Option<(Vec<KeyVal>, Row)>,
    last: Option<Vec<KeyVal>>,
    name: &'static str,
}

impl<R: Rows> Side<R> {
    async fn advance(&mut self, l: &Layout<'_>) -> DbResult<()> {
        self.cur = match self.rows.next_row().await? {
            None => None,
            Some(row) => {
                let key: Vec<KeyVal> = (0..l.key_n)
                    .map(|i| key_val(l.modes[i], &l.cats[i], &row[i]))
                    .collect();
                if let Some(prev) = &self.last {
                    if keys_cmp(prev, &key) != Ordering::Less {
                        let show = |k: &[KeyVal]| {
                            k.iter()
                                .map(|v| format!("{v:?}"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        };
                        return Err(DbError::query(tr!(
                            DATA_DIFF_ROWS_NAME_WERENT_READ_KEY,
                            name = self.name,
                            prev = show(prev),
                            key = show(&key)
                        ))
                        .with_hint(trs!(DATA_DIFF_KEY_COLUMNS_COLLATION_COMPARISON_DONT))
                        .with_code("DATA_DIFF_ORDER"));
                    }
                }
                self.last = Some(key.clone());
                Some((key, row))
            }
        };
        Ok(())
    }
}

/// Compares two sorted row streams.
pub async fn merge<A: Rows, B: Rows, S: Sink>(
    l: &Layout<'_>,
    a: A,
    b: B,
    sink: &mut S,
) -> DbResult<Counts> {
    let mut src = Side {
        rows: a,
        cur: None,
        last: None,
        name: trs!(DATA_DIFF_SOURCE_WORD),
    };
    let mut tgt = Side {
        rows: b,
        cur: None,
        last: None,
        name: trs!(DATA_DIFF_TARGET_WORD),
    };
    src.advance(l).await?;
    tgt.advance(l).await?;
    let mut c = Counts::default();
    let mut next_tick = TICK_EVERY;
    loop {
        let order = match (&src.cur, &tgt.cur) {
            (None, None) => break,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some((ka, _)), Some((kb, _))) => keys_cmp(ka, kb),
        };
        match order {
            Ordering::Less => {
                let (_, row) = src.cur.take().expect("source row");
                c.only_source += 1;
                c.source_rows += 1;
                sink.found(Found::OnlySource(row)).await?;
                src.advance(l).await?;
            }
            Ordering::Greater => {
                let (_, row) = tgt.cur.take().expect("target row");
                c.only_target += 1;
                c.target_rows += 1;
                sink.found(Found::OnlyTarget(row)).await?;
                tgt.advance(l).await?;
            }
            Ordering::Equal => {
                let (_, ra) = src.cur.take().expect("source row");
                let (_, rb) = tgt.cur.take().expect("target row");
                c.source_rows += 1;
                c.target_rows += 1;
                let cols: Vec<u16> = l
                    .compared
                    .iter()
                    .copied()
                    .filter(|&i| !same(l.kind, &l.cats[i], &ra[i], &rb[i], l.opts))
                    .map(|i| i as u16)
                    .collect();
                if cols.is_empty() {
                    c.same += 1;
                } else {
                    c.different += 1;
                    sink.found(Found::Different {
                        src: ra,
                        tgt: rb,
                        cols,
                    })
                    .await?;
                }
                src.advance(l).await?;
                tgt.advance(l).await?;
            }
        }
        let seen = c.source_rows.max(c.target_rows);
        if seen >= next_tick {
            next_tick = seen + TICK_EVERY;
            sink.tick(&c).await?;
        }
    }
    sink.tick(&c).await?;
    Ok(c)
}

/// Rows from a vector (tests).
pub struct VecRows(pub std::vec::IntoIter<Row>);

impl Rows for VecRows {
    async fn next_row(&mut self) -> DbResult<Option<Row>> {
        Ok(self.0.next())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Collect(Vec<Found>, u32);
    impl Sink for Collect {
        async fn found(&mut self, f: Found) -> DbResult<()> {
            self.0.push(f);
            Ok(())
        }
        async fn tick(&mut self, _: &Counts) -> DbResult<()> {
            self.1 += 1;
            Ok(())
        }
    }

    fn t(s: &str) -> RawValue {
        RawValue::Text(s.into())
    }
    fn rows(v: &[&[&str]]) -> VecRows {
        VecRows(
            v.iter()
                .map(|r| {
                    r.iter()
                        .map(|s| if *s == "∅" { RawValue::Null } else { t(s) })
                        .collect()
                })
                .collect::<Vec<_>>()
                .into_iter(),
        )
    }

    async fn run(
        key_n: usize,
        cats: &[Cat],
        a: VecRows,
        b: VecRows,
    ) -> DbResult<(Counts, Vec<Found>)> {
        let modes: Vec<KeyMode> = cats[..key_n]
            .iter()
            .map(|c| super::super::value::key_mode(DbKind::Postgres, c))
            .collect();
        let compared: Vec<usize> = (key_n..cats.len()).collect();
        let l = Layout {
            kind: DbKind::Postgres,
            cats,
            modes: &modes,
            key_n,
            compared: &compared,
            opts: CompareOpts::default(),
        };
        let mut sink = Collect::default();
        let c = merge(&l, a, b, &mut sink).await?;
        Ok((c, sink.0))
    }

    fn block<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn empty_tables() {
        let (c, f) = block(run(1, &[Cat::Int, Cat::Text], rows(&[]), rows(&[]))).unwrap();
        assert_eq!(c, Counts::default());
        assert!(f.is_empty());
    }

    #[test]
    fn one_side_only() {
        let (c, f) = block(run(
            1,
            &[Cat::Int, Cat::Text],
            rows(&[&["1", "a"], &["2", "b"]]),
            rows(&[]),
        ))
        .unwrap();
        assert_eq!((c.only_source, c.only_target, c.same), (2, 0, 0));
        assert_eq!(f.len(), 2);
        let (c, _) = block(run(
            1,
            &[Cat::Int, Cat::Text],
            rows(&[]),
            rows(&[&["5", "x"]]),
        ))
        .unwrap();
        assert_eq!((c.only_source, c.only_target), (0, 1));
    }

    #[test]
    fn interleaved_numeric_keys() {
        // 9 < 10 numerically (as the database sorted), not as text.
        let a = rows(&[&["1", "a"], &["9", "b"], &["10", "c"], &["12", "d"]]);
        let b = rows(&[&["1", "a"], &["10", "C"], &["11", "e"], &["12", "d"]]);
        let (c, f) = block(run(1, &[Cat::Int, Cat::Text], a, b)).unwrap();
        assert_eq!(
            (c.only_source, c.only_target, c.different, c.same),
            (1, 1, 1, 2)
        );
        assert_eq!(f[0], Found::OnlySource(vec![t("9"), t("b")]));
        assert_eq!(
            f[1],
            Found::Different {
                src: vec![t("10"), t("c")],
                tgt: vec![t("10"), t("C")],
                cols: vec![1]
            }
        );
        assert_eq!(f[2], Found::OnlyTarget(vec![t("11"), t("e")]));
    }

    #[test]
    fn composite_keys() {
        let cats = [Cat::Int, Cat::Text, Cat::Decimal, Cat::Text];
        let a = rows(&[
            &["1", "a", "1.50", "x"],
            &["1", "b", "2", "∅"],
            &["2", "a", "3", "z"],
        ]);
        let b = rows(&[
            &["1", "a", "1.5", "x"],
            &["1", "b", "2", ""],
            &["2", "A", "3", "z"],
        ]);
        let (c, f) = block(run(2, &cats, a, b)).unwrap();
        // ("2","A") < ("2","a") in binary order: only in target, then ("2","a") only in source.
        assert_eq!(
            (c.same, c.different, c.only_source, c.only_target),
            (1, 1, 1, 1)
        );
        assert!(matches!(&f[0], Found::Different { cols, .. } if cols == &vec![3]));
        // NULL ≠ ''
    }

    #[test]
    fn unsorted_input_is_an_error() {
        let a = rows(&[&["2", "a"], &["1", "b"]]);
        let e = block(run(1, &[Cat::Int, Cat::Text], a, rows(&[]))).unwrap_err();
        assert_eq!(e.code.as_deref(), Some("DATA_DIFF_ORDER"));
        let dup = rows(&[&["1", "a"], &["1", "b"]]);
        assert!(block(run(1, &[Cat::Int, Cat::Text], rows(&[]), dup)).is_err());
    }

    #[test]
    fn many_rows_tick() {
        let n = 10_000;
        let a: Vec<Row> = (0..n).map(|i| vec![RawValue::Int(i), t("v")]).collect();
        let b: Vec<Row> = (0..n)
            .filter(|i| i % 1000 != 7)
            .map(|i| vec![RawValue::Int(i), t(if i == 5 { "w" } else { "v" })])
            .collect();
        let modes = [KeyMode::Num];
        let cats = [Cat::Int, Cat::Text];
        let l = Layout {
            kind: DbKind::Postgres,
            cats: &cats,
            modes: &modes,
            key_n: 1,
            compared: &[1],
            opts: CompareOpts::default(),
        };
        let mut sink = Collect::default();
        let c = block(merge(
            &l,
            VecRows(a.into_iter()),
            VecRows(b.into_iter()),
            &mut sink,
        ))
        .unwrap();
        assert_eq!((c.only_source, c.different, c.same), (10, 1, n as u64 - 11));
        assert!(sink.1 >= 2);
    }
}
