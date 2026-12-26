//! SQLite `EXPLAIN QUERY PLAN`: rows of `(id, parent, notused, detail)`, parent 0 = top level.
//! The detail text is all there is: `SCAN o` (every row), `SEARCH c USING INDEX ix (a=?)`,
//! `USE TEMP B-TREE FOR ORDER BY`, subqueries, compound queries. SQLite keeps no per-node
//! statistics, so there is no ANALYZE; tables are named by alias when the query gave one
//! (`run.rs` maps them back and counts rows so big scans can be told from small ones).

use super::{ExplainMode, NodeKind, Plan, PlanFormat, PlanNode, PlanTable};
use crate::drivers::DbKind;

/// One `EXPLAIN QUERY PLAN` row.
#[derive(Debug, Clone)]
pub struct EqpRow {
    pub id: i64,
    pub parent: i64,
    pub detail: String,
}

/// `aliases`: (table, alias) pairs from the statement, to name tables by their real name.
pub fn parse(rows: &[EqpRow], aliases: &[(String, String)]) -> Plan {
    let mut plan = Plan::new(
        DbKind::Sqlite,
        ExplainMode::Estimate,
        PlanFormat::SqliteQueryPlan,
    );
    plan.raw = rows
        .iter()
        .map(|r| format!("{}\t{}\t{}", r.id, r.parent, r.detail))
        .collect::<Vec<_>>()
        .join("\n");
    // SQLite ids are addresses in the program; a parent always comes before its children.
    let mut ids: Vec<(i64, usize)> = Vec::new();
    for r in rows {
        let parent = ids
            .iter()
            .rev()
            .find(|(id, _)| *id == r.parent)
            .map(|&(_, n)| n);
        let node = node(&r.detail, aliases);
        let n = plan.push(parent, node);
        ids.push((r.id, n));
    }
    plan.summarize_nodes();
    plan
}

/// The bytecode program (`EXPLAIN`), for the raw view.
pub fn bytecode(columns: Vec<String>, rows: Vec<Vec<Option<String>>>) -> PlanTable {
    PlanTable { columns, rows }
}

fn node(detail: &str, aliases: &[(String, String)]) -> PlanNode {
    let mut n = PlanNode::new(detail);
    let words: Vec<&str> = detail.split_whitespace().collect();
    let first = words.first().copied().unwrap_or("");
    match first {
        "SCAN" | "SEARCH" => scan(&mut n, detail, aliases),
        "USE" if detail.starts_with("USE TEMP B-TREE FOR ") => {
            let what = &detail["USE TEMP B-TREE FOR ".len()..];
            n.label = match what {
                "ORDER BY" => trs!(EXPLAIN_SORT_TEMPORARY_B_TREE_ORDER).into(),
                "GROUP BY" => trs!(EXPLAIN_GROUP_TEMPORARY_B_TREE_GROUP).into(),
                "DISTINCT" => trs!(EXPLAIN_DE_DUPLICATE_TEMPORARY_B_TREE).into(),
                w if w.contains("ORDER BY") => tr!(EXPLAIN_SORT_TEMPORARY_B_TREE_W, w),
                w => tr!(EXPLAIN_TEMPORARY_B_TREE_W, w),
            };
            n.kind = if what.contains("ORDER BY") {
                NodeKind::Sort
            } else {
                NodeKind::Aggregate
            };
            n.temp_table = true;
        }
        _ => {
            let (label, kind) =
                if detail.contains("SCALAR SUBQUERY") || detail.contains("LIST SUBQUERY") {
                    let correlated = detail.starts_with("CORRELATED");
                    let what = if detail.contains("SCALAR") {
                        trs!(EXPLAIN_SCALAR_SUBQUERY)
                    } else {
                        trs!(EXPLAIN_LIST_SUBQUERY)
                    };
                    (
                        if correlated {
                            tr!(EXPLAIN_CORRELATED_WHAT_RUNS_ONCE_PER, what)
                        } else {
                            what.to_owned()
                        },
                        NodeKind::Subquery,
                    )
                } else if let Some(name) = detail.strip_prefix("CO-ROUTINE ") {
                    (
                        tr!(EXPLAIN_COROUTINE_SUBQUERY_NAME, name),
                        NodeKind::Subquery,
                    )
                } else if let Some(name) = detail.strip_prefix("MATERIALIZE ") {
                    (tr!(EXPLAIN_MATERIALIZE_NAME, name), NodeKind::Materialize)
                } else if detail == "COMPOUND QUERY" {
                    (
                        trs!(EXPLAIN_COMPOUND_QUERY_UNION_ETC).into(),
                        NodeKind::Combine,
                    )
                } else if detail == "LEFT-MOST SUBQUERY" {
                    (trs!(EXPLAIN_FIRST_SUBQUERY).into(), NodeKind::Subquery)
                } else if detail.starts_with("UNION ALL") {
                    ("UNION ALL".into(), NodeKind::Combine)
                } else if detail.starts_with("UNION USING TEMP B-TREE") {
                    (
                        trs!(EXPLAIN_UNION_TEMPORARY_B_TREE_DE).into(),
                        NodeKind::Combine,
                    )
                } else if detail.starts_with("INTERSECT USING TEMP B-TREE") {
                    (
                        trs!(EXPLAIN_INTERSECT_TEMPORARY_B_TREE).into(),
                        NodeKind::Combine,
                    )
                } else if detail.starts_with("EXCEPT USING TEMP B-TREE") {
                    (
                        trs!(EXPLAIN_EXCEPT_TEMPORARY_B_TREE).into(),
                        NodeKind::Combine,
                    )
                } else if detail.starts_with("MERGE (") {
                    (
                        tr!(EXPLAIN_MERGE_DETAIL, detail = &detail["MERGE ".len()..]),
                        NodeKind::Combine,
                    )
                } else if detail == "LEFT" {
                    (trs!(EXPLAIN_LEFT).into(), NodeKind::Subquery)
                } else if detail == "RIGHT" {
                    (trs!(EXPLAIN_RIGHT).into(), NodeKind::Subquery)
                } else if detail == "MULTI-INDEX OR" {
                    (trs!(EXPLAIN_MULTI_INDEX).into(), NodeKind::Combine)
                } else if let Some(i) = detail.strip_prefix("INDEX ") {
                    (tr!(EXPLAIN_BRANCH_I, i), NodeKind::Subquery)
                } else if detail.starts_with("BLOOM FILTER ON ") {
                    (trs!(EXPLAIN_BLOOM_FILTER).into(), NodeKind::Filter)
                } else if detail == "SETUP" {
                    (trs!(EXPLAIN_PREPARE).into(), NodeKind::Other)
                } else if detail == "RECURSIVE STEP" {
                    (trs!(EXPLAIN_RECURSIVE_STEP).into(), NodeKind::Other)
                } else if detail.starts_with("RIGHT-JOIN") {
                    (trs!(EXPLAIN_RIGHT_JOIN_FILL_ROWS).into(), NodeKind::Join)
                } else {
                    (first.to_owned(), NodeKind::Other)
                };
            n.label = label;
            n.kind = kind;
        }
    }
    if n.label.is_empty() {
        n.label = detail.to_owned();
    }
    n
}

/// `SCAN t`, `SCAN t USING [COVERING] INDEX ix`, `SEARCH t USING INDEX ix (a=? AND b>?)`,
/// `SEARCH t USING INTEGER PRIMARY KEY (rowid=?)`, `SEARCH t USING AUTOMATIC COVERING INDEX (x=?)`,
/// `SCAN CONSTANT ROW`, `SCAN t VIRTUAL TABLE INDEX 0:`, `SCAN (subquery-1)`.
fn scan(n: &mut PlanNode, detail: &str, aliases: &[(String, String)]) {
    let search = detail.starts_with("SEARCH");
    let rest = detail.split_once(' ').map(|(_, r)| r).unwrap_or("");
    // Older SQLite writes `SCAN TABLE t AS a` / `SEARCH SUBQUERY 2`.
    let rest = rest.strip_prefix("TABLE ").unwrap_or(rest);
    if rest == "CONSTANT ROW" || rest.ends_with("CONSTANT ROWS") {
        n.label = trs!(EXPLAIN_CONSTANT_ROW).into();
        n.kind = NodeKind::OtherScan;
        return;
    }
    let (name, tail) = match rest.split_once(' ') {
        Some((name, tail)) => (name, tail),
        None => (rest, ""),
    };
    // `SCAN t AS a` (old) / `SCAN a` (3.36+).
    let (name, tail) = match tail.strip_prefix("AS ") {
        Some(t) => {
            let (alias, tail) = t.split_once(' ').unwrap_or((t, ""));
            n.alias = Some(alias.to_owned());
            (name, tail)
        }
        None => (name, tail),
    };
    let tail = tail.strip_prefix("EXISTS ").unwrap_or(tail);
    if name.starts_with('(') || name.starts_with("SUBQUERY") || name.starts_with("CTE") {
        n.label = if search {
            trs!(EXPLAIN_SEARCH_SUBQUERY_RESULT).into()
        } else {
            trs!(EXPLAIN_SCAN_SUBQUERY_RESULT).into()
        };
        n.kind = NodeKind::OtherScan;
        return;
    }
    match aliases
        .iter()
        .find(|(_, a)| a == name)
        .or_else(|| aliases.iter().find(|(t, _)| t.eq_ignore_ascii_case(name)))
    {
        Some((table, alias)) => {
            n.relation = Some(table.clone());
            if alias != table {
                n.alias = Some(alias.clone());
            }
        }
        None => n.relation = Some(name.to_owned()),
    }
    let cond = |s: &str| {
        s.rfind(" (")
            .map(|i| s[i + 2..].trim_end_matches(')').to_owned())
    };
    if tail.starts_with("VIRTUAL TABLE") {
        n.label = trs!(EXPLAIN_VIRTUAL_TABLE).into();
        n.kind = NodeKind::OtherScan;
        n.detail = Some(tail.to_owned());
    } else if let Some(ix) = tail.strip_prefix("USING ") {
        let covering = ix.contains("COVERING INDEX");
        let automatic = ix.contains("AUTOMATIC");
        if ix.starts_with("INTEGER PRIMARY KEY") || ix.starts_with("ROWID") {
            n.index = Some("rowid".into());
            n.label = trs!(EXPLAIN_SEARCH_PRIMARY_KEY_ROWID).into();
            n.kind = NodeKind::IndexScan;
        } else if automatic {
            n.index = Some(trs!(EXPLAIN_AUTOMATIC_INDEX).into());
            n.label = if search {
                trs!(EXPLAIN_SEARCH_TEMPORARY_AUTOMATIC_INDEX).into()
            } else {
                trs!(EXPLAIN_SCAN_TEMPORARY_AUTOMATIC_INDEX).into()
            };
            n.kind = NodeKind::IndexScan;
            n.detail = Some(trs!(EXPLAIN_SQLITE_BUILDS_INDEX_TEMPORARILY_EVERY).into());
        } else {
            let after = ix
                .trim_start_matches("COVERING ")
                .trim_start_matches("INDEX ")
                .trim_start_matches("PRIMARY KEY");
            let name = after.split(" (").next().unwrap_or(after).trim();
            n.index = Some(if name.is_empty() {
                "PRIMARY KEY".into()
            } else {
                name.to_owned()
            });
            (n.label, n.kind) = match (search, covering) {
                (true, true) => (
                    trs!(EXPLAIN_INDEX_SEARCH_COVERING_INDEX).into(),
                    NodeKind::IndexOnlyScan,
                ),
                (true, false) => (trs!(EXPLAIN_INDEX_SEARCH).into(), NodeKind::IndexScan),
                (false, true) => (
                    trs!(EXPLAIN_FULL_INDEX_SCAN_COVERING_INDEX).into(),
                    NodeKind::FullIndexScan,
                ),
                (false, false) => (
                    trs!(EXPLAIN_FULL_INDEX_SCAN).into(),
                    NodeKind::FullIndexScan,
                ),
            };
        }
        if let Some(c) = cond(ix) {
            n.condition(&crate::i18n::msg::EXPLAIN_COND_INDEX, c);
        }
    } else if search {
        n.label = trs!(EXPLAIN_SEARCH).into();
        n.kind = NodeKind::IndexScan;
    } else {
        n.label = trs!(EXPLAIN_FULL_TABLE_SCAN).into();
        n.kind = NodeKind::FullScan;
    }
}

#[cfg(test)]
pub(crate) fn rows_from_tsv(text: &str) -> Vec<EqpRow> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let mut p = l.splitn(4, '\t');
            let id = p.next().unwrap().parse().unwrap();
            let parent = p.next().unwrap().parse().unwrap();
            let _ = p.next();
            EqpRow {
                id,
                parent,
                detail: p.next().unwrap().to_owned(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explain::test_util::*;
    use crate::explain::{issues, IssueKind};

    #[test]
    fn join_with_temp_btrees() {
        let aliases = vec![
            ("orders".to_owned(), "o".to_owned()),
            ("customers".to_owned(), "c".to_owned()),
        ];
        let mut plan = parse(
            &rows_from_tsv(include_str!("fixtures/sqlite_eqp_join.tsv")),
            &aliases,
        );
        // A bigger orders table than the fixture had, as run.rs counts it.
        plan.nodes[0].table_rows = Some(20_000.0);
        issues::detect(&mut plan, Some("select c.city, count(*) n from orders o join customers c on c.id = o.customer_id where o.status = 'paid' group by c.city order by n desc"));
        check_tree(&plan);
        assert_eq!(plan.roots.len(), 4);
        let o = &plan.nodes[0];
        assert_eq!((o.label.as_str(), o.kind), ("全表扫描", NodeKind::FullScan));
        assert_eq!(
            (o.relation.as_deref(), o.alias.as_deref()),
            (Some("orders"), Some("o"))
        );
        let c = &plan.nodes[1];
        assert_eq!(
            (c.kind, c.index.as_deref()),
            (NodeKind::IndexScan, Some("rowid"))
        );
        assert_eq!(c.conditions[0].value, "rowid=?");
        assert!(plan.nodes[2].temp_table && plan.nodes[3].temp_table);
        assert_eq!(plan.summary.full_scans, ["orders"]);
        let fs = plan
            .issues
            .iter()
            .find(|i| i.kind == IssueKind::FullScan)
            .unwrap();
        assert_eq!(fs.index.as_ref().unwrap().columns, ["status"]);
        assert!(has_issue(&plan, IssueKind::TempTable));
    }

    #[test]
    fn subqueries_and_compound() {
        let mut plan = parse(
            &rows_from_tsv(include_str!("fixtures/sqlite_eqp_subquery.tsv")),
            &[],
        );
        issues::detect(&mut plan, None);
        check_tree(&plan);
        assert_eq!(plan.roots.len(), 1);
        let merge = &plan.nodes[0];
        assert_eq!(merge.kind, NodeKind::Combine);
        assert_eq!(merge.children.len(), 2);
        let scalar = plan
            .nodes
            .iter()
            .find(|n| n.op == "SCALAR SUBQUERY 1")
            .unwrap();
        assert_eq!(scalar.kind, NodeKind::Subquery);
        assert_eq!(
            plan.nodes[scalar.children[0]].relation.as_deref(),
            Some("orders")
        );
        let exists = plan
            .nodes
            .iter()
            .find(|n| n.op.starts_with("SEARCH i EXISTS"))
            .unwrap();
        assert_eq!(exists.kind, NodeKind::IndexOnlyScan);
        assert_eq!(
            exists.index.as_deref(),
            Some("sqlite_autoindex_order_items_1")
        );
        assert_eq!(exists.relation.as_deref(), Some("i"));
        // No sizes known: full scans are only mentioned, gently.
        assert!(plan
            .issues
            .iter()
            .filter(|i| i.kind == IssueKind::FullScan)
            .all(|i| i.severity == crate::explain::Severity::Info));
    }

    #[test]
    fn detail_forms() {
        let n = node("SEARCH t USING AUTOMATIC COVERING INDEX (x=?)", &[]);
        assert_eq!(
            (n.kind, n.index.as_deref()),
            (NodeKind::IndexScan, Some("（自动索引）"))
        );
        let n = node("SCAN TABLE orders AS o USING COVERING INDEX ix_a", &[]);
        assert_eq!(
            (n.kind, n.alias.as_deref(), n.index.as_deref()),
            (NodeKind::FullIndexScan, Some("o"), Some("ix_a"))
        );
        let n = node(
            "SEARCH orders USING INDEX idx_orders_customer (customer_id=? AND ordered_at>?)",
            &[],
        );
        assert_eq!(n.conditions[0].value, "customer_id=? AND ordered_at>?");
        assert_eq!(n.index.as_deref(), Some("idx_orders_customer"));
        let n = node("SCAN CONSTANT ROW", &[]);
        assert_eq!(n.kind, NodeKind::OtherScan);
        let n = node("CORRELATED SCALAR SUBQUERY 2", &[]);
        assert!(n.label.starts_with("相关"));
        let n = node("SCAN (subquery-1)", &[]);
        assert_eq!(n.kind, NodeKind::OtherScan);
    }
}
