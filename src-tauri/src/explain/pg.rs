//! PostgreSQL `EXPLAIN (FORMAT JSON [, ANALYZE, BUFFERS], VERBOSE, SETTINGS)`.
//!
//! The JSON is one object per statement: `Plan` (a tree through `Plans`), `Planning Time`,
//! `Execution Time`, `Triggers`, `Settings`, `JIT`. Times are per loop: a node's time over all
//! loops is `Actual Total Time × Actual Loops`; for parallel nodes the loops are the worker
//! processes, which run at the same time, so the wall clock is divided by the number of them.
//! `Rows Removed by …` are per-loop averages too.

use serde_json::{Map, Value};

use super::{
    fmt_num, json_text, num, Buffers, ExplainMode, NodeKind, Plan, PlanFormat, PlanNode, Prop,
};
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};

/// Properties shown as conditions, with their labels.
fn conditions() -> [(&'static str, &'static crate::i18n::Msg); 11] {
    [
        ("Index Cond", &crate::i18n::msg::EXPLAIN_COND_INDEX),
        ("Recheck Cond", &crate::i18n::msg::EXPLAIN_RECHECK_CONDITION),
        ("Hash Cond", &crate::i18n::msg::EXPLAIN_COND_HASH),
        ("Merge Cond", &crate::i18n::msg::EXPLAIN_MERGE_CONDITION),
        ("Join Filter", &crate::i18n::msg::EXPLAIN_COND_JOIN_FILTER),
        ("One-Time Filter", &crate::i18n::msg::EXPLAIN_ONE_TIME_CONDITION),
        ("TID Cond", &crate::i18n::msg::EXPLAIN_ROW_ID_CONDITION),
        ("Sort Key", &crate::i18n::msg::EXPLAIN_SORT_KEY),
        ("Presorted Key", &crate::i18n::msg::EXPLAIN_PRESORTED_KEY),
        ("Group Key", &crate::i18n::msg::EXPLAIN_GROUP_KEY),
        ("Cache Key", &crate::i18n::msg::EXPLAIN_CACHE_KEY),
    ]
}

pub fn parse(text: &str, mode: ExplainMode) -> DbResult<Plan> {
    let value: Value = serde_json::from_str(text.trim())
        .map_err(|e| DbError::internal(tr!(EXPLAIN_CANT_READ_PLAN_POSTGRESQL_RETURNED, e)))?;
    let top = match &value {
        Value::Array(a) => a.first().and_then(Value::as_object),
        Value::Object(o) => Some(o),
        _ => None,
    }
    .ok_or_else(|| DbError::internal(trs!(EXPLAIN_PLAN_POSTGRESQL_RETURNED_EMPTY)))?;
    let root = top
        .get("Plan")
        .and_then(Value::as_object)
        .ok_or_else(|| DbError::internal(trs!(EXPLAIN_PLAN_POSTGRESQL_RETURNED_HAS_NO)))?;

    let mut plan = Plan::new(DbKind::Postgres, mode, PlanFormat::PgJson);
    plan.raw = serde_json::to_string_pretty(&value).unwrap_or_else(|_| text.to_owned());
    add(&mut plan, None, root, mode, 0.0);

    let s = &mut plan.summary;
    s.planning_ms = num(top.get("Planning Time"));
    s.total_ms = num(top.get("Execution Time"));
    if let Some(Value::Array(triggers)) = top.get("Triggers") {
        for t in triggers {
            let name = t.get("Trigger Name").map(json_text).unwrap_or_default();
            let rel = t.get("Relation").map(json_text).unwrap_or_default();
            let time = num(t.get("Time"))
                .map(|v| format!("{} ms", fmt_num(v)))
                .unwrap_or_default();
            let calls = num(t.get("Calls"))
                .map(|v| tr!(EXPLAIN_TIMES, times = fmt_num(v)))
                .unwrap_or_default();
            s.triggers.push(Prop {
                id: "",
                key: tr!(EXPLAIN_NAME_REL, name, rel),
                value: format!("{time}{calls}"),
            });
        }
    }
    if let Some(Value::Object(settings)) = top.get("Settings") {
        for (k, v) in settings {
            s.settings.push(Prop {
                id: "",
                key: k.clone(),
                value: json_text(v),
            });
        }
    }
    if let Some(Value::Object(jit)) = top.get("JIT") {
        let functions = num(jit.get("Functions")).map(fmt_num).unwrap_or_default();
        let total = jit
            .get("Timing")
            .and_then(|t| t.get("Total"))
            .and_then(|t| num(Some(t)))
            .map(|v| tr!(EXPLAIN_MS, ms = fmt_num(v)))
            .unwrap_or_default();
        s.jit = Some(tr!(EXPLAIN_FUNCTIONS_FUNCTIONS_TOTAL, functions, total));
    }
    if let Some(&r) = plan.roots.first() {
        plan.summary.rows_out = plan.nodes[r].total_act_rows().or(plan.nodes[r].est_rows);
    }
    plan.compute_self();
    plan.summarize_nodes();
    Ok(plan)
}

/// Adds `n` and its inputs. `workers`: processes sharing the work under a Gather (0 = none).
fn add(
    plan: &mut Plan,
    parent: Option<usize>,
    n: &Map<String, Value>,
    mode: ExplainMode,
    workers: f64,
) {
    let mut node = node(n, mode, workers);
    // Workers under Gather / Gather Merge: their loops are processes running side by side.
    let gather = matches!(
        n.get("Node Type").and_then(Value::as_str),
        Some("Gather" | "Gather Merge")
    );
    let below = if gather {
        num(n.get("Workers Launched"))
            .or(num(n.get("Workers Planned")))
            .unwrap_or(0.0)
    } else {
        workers
    };
    if gather {
        node.workers_planned = num(n.get("Workers Planned"));
        node.workers_launched = num(n.get("Workers Launched"));
    }
    let id = plan.push(parent, node);
    if let Some(Value::Array(children)) = n.get("Plans") {
        for c in children.iter().filter_map(Value::as_object) {
            add(plan, Some(id), c, mode, below);
        }
    }
}

fn node(n: &Map<String, Value>, mode: ExplainMode, workers: f64) -> PlanNode {
    let s = |k: &str| n.get(k).and_then(Value::as_str);
    let node_type = s("Node Type").unwrap_or("?");
    let parallel = n
        .get("Parallel Aware")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (op, label, kind, detail) = describe(node_type, n, parallel);
    let mut node = PlanNode::new(op);
    node.label = label;
    node.kind = kind;
    node.detail = detail;

    node.role = match (s("Parent Relationship"), s("Subplan Name")) {
        (_, Some(name)) => Some(name.to_owned()),
        (Some("Member"), _) => None,
        _ => None,
    };
    node.relation = s("Relation Name")
        .or(s("CTE Name"))
        .or(s("Function Name"))
        .or(s("Tuplestore Name"))
        .map(str::to_owned);
    node.schema = s("Schema").map(str::to_owned);
    node.alias = s("Alias").map(str::to_owned);
    if node.relation.is_none() && node_type == "Subquery Scan" {
        node.relation = node.alias.clone();
    }
    node.index = s("Index Name").map(str::to_owned);

    node.est_rows = num(n.get("Plan Rows"));
    node.startup_cost = num(n.get("Startup Cost"));
    node.total_cost = num(n.get("Total Cost"));
    if mode == ExplainMode::Analyze {
        let loops = num(n.get("Actual Loops"));
        node.loops = loops;
        if loops == Some(0.0) {
            node.never_executed = true;
        } else {
            node.act_rows = num(n.get("Actual Rows"));
            if let (Some(t), Some(l)) = (num(n.get("Actual Total Time")), loops) {
                // Parallel processes run side by side: wall clock, not the sum.
                let processes =
                    if workers > 0.0 && node_type != "Gather" && node_type != "Gather Merge" {
                        workers + 1.0
                    } else {
                        1.0
                    };
                node.time_ms = Some(t * l / processes.min(l.max(1.0)));
            }
        }
    }

    if let Some(f) = s("Filter") {
        node.filter = Some(f.to_owned());
        if let Some(r) = num(n.get("Rows Removed by Filter")) {
            node.removed_rows = Some(r * node.loops.unwrap_or(1.0));
        }
    }
    for (key, label) in conditions() {
        if let Some(v) = n.get(key) {
            node.condition(label, json_text(v));
        }
    }
    if let Some(r) = num(n.get("Rows Removed by Join Filter")) {
        node.condition(
            &crate::i18n::msg::EXPLAIN_ROWS_REMOVED_JOIN_FILTER,
            fmt_num(r * node.loops.unwrap_or(1.0)),
        );
    }
    if let Some(method) = s("Sort Method") {
        let space = match (num(n.get("Sort Space Used")), s("Sort Space Type")) {
            (Some(v), Some("Disk")) => tr!(EXPLAIN_DISK_KB, kb = fmt_num(v)),
            (Some(v), Some(_)) => tr!(EXPLAIN_MEMORY_KB, kb = fmt_num(v)),
            _ => String::new(),
        };
        node.condition(&crate::i18n::msg::EXPLAIN_SORT_METHOD, format!("{method}{space}"));
        if s("Sort Space Type") == Some("Disk") || method.starts_with("external") {
            node.spill = Some(format!("{method}{space}"));
        }
    }
    // Hash: batches beyond the planned ones mean the table did not fit in work_mem.
    if let Some(b) = num(n.get("Hash Batches")) {
        node.batches = Some(b);
        let orig = num(n.get("Original Hash Batches"))
            .filter(|o| *o != b)
            .map(|o| tr!(EXPLAIN_PLANNED, planned = fmt_num(o)))
            .unwrap_or_default();
        node.condition(&crate::i18n::msg::EXPLAIN_HASH_BATCHES, format!("{}{orig}", fmt_num(b)));
    }
    if let Some(b) = num(n.get("HashAgg Batches")) {
        node.batches = Some(b);
        if b > 1.0 {
            let disk = num(n.get("Disk Usage"))
                .map(|d| tr!(EXPLAIN_DISK_KB, kb = fmt_num(d)))
                .unwrap_or_default();
            node.spill = Some(tr!(
                EXPLAIN_HASH_AGGREGATE_SPLIT_INTO_BATCHES,
                batches = fmt_num(b),
                disk
            ));
        }
    }
    if node.workers_planned.is_none() {
        node.workers_planned = num(n.get("Workers Planned"));
        node.workers_launched = num(n.get("Workers Launched"));
    }

    let mut b = Buffers::default();
    let mut any = false;
    for (key, slot) in [
        ("Shared Hit Blocks", &mut b.shared_hit),
        ("Shared Read Blocks", &mut b.shared_read),
        ("Shared Dirtied Blocks", &mut b.shared_dirtied),
        ("Shared Written Blocks", &mut b.shared_written),
        ("Local Hit Blocks", &mut b.local_hit),
        ("Local Read Blocks", &mut b.local_read),
        ("Temp Read Blocks", &mut b.temp_read),
        ("Temp Written Blocks", &mut b.temp_written),
    ] {
        if let Some(v) = num(n.get(key)) {
            *slot = v;
            any = true;
        }
    }
    if any {
        node.buffers = Some(b);
    }

    for (k, v) in n {
        if k == "Plans" {
            continue;
        }
        node.props.push(Prop {
                id: "",
            key: k.clone(),
            value: json_text(v),
        });
    }
    node
}

/// Original name (as in the text format), Chinese label, kind, extra words.
fn describe(
    node_type: &str,
    n: &Map<String, Value>,
    parallel: bool,
) -> (String, String, NodeKind, Option<String>) {
    let s = |k: &str| n.get(k).and_then(Value::as_str);
    let par = |op: &str| {
        if parallel {
            format!("Parallel {op}")
        } else {
            op.to_owned()
        }
    };
    let par_zh = |zh: &str| {
        if parallel {
            tr!(EXPLAIN_PARALLEL_ZH, zh)
        } else {
            zh.to_owned()
        }
    };
    let backward =
        (s("Scan Direction") == Some("Backward")).then(|| trs!(EXPLAIN_BACKWARD).to_owned());
    match node_type {
        "Seq Scan" => (
            par("Seq Scan"),
            par_zh(trs!(EXPLAIN_FULL_TABLE_SCAN)),
            NodeKind::FullScan,
            None,
        ),
        "Index Scan" => (
            par("Index Scan"),
            par_zh(trs!(EXPLAIN_INDEX_SCAN)),
            NodeKind::IndexScan,
            backward,
        ),
        "Index Only Scan" => (
            par("Index Only Scan"),
            par_zh(trs!(EXPLAIN_INDEX_ONLY_SCAN)),
            NodeKind::IndexOnlyScan,
            backward,
        ),
        "Bitmap Index Scan" => (
            "Bitmap Index Scan".into(),
            trs!(EXPLAIN_BITMAP_INDEX_SCAN).into(),
            NodeKind::IndexScan,
            None,
        ),
        "Bitmap Heap Scan" => (
            par("Bitmap Heap Scan"),
            par_zh(trs!(EXPLAIN_BITMAP_HEAP_SCAN)),
            NodeKind::IndexScan,
            None,
        ),
        "BitmapAnd" => (
            "BitmapAnd".into(),
            trs!(EXPLAIN_BITMAP_AND).into(),
            NodeKind::Combine,
            None,
        ),
        "BitmapOr" => (
            "BitmapOr".into(),
            trs!(EXPLAIN_BITMAP).into(),
            NodeKind::Combine,
            None,
        ),
        "Tid Scan" | "Tid Range Scan" => (
            node_type.into(),
            trs!(EXPLAIN_SCAN_ROW_ID).into(),
            NodeKind::OtherScan,
            None,
        ),
        "Sample Scan" => (
            node_type.into(),
            trs!(EXPLAIN_SAMPLE_SCAN).into(),
            NodeKind::OtherScan,
            None,
        ),
        "Subquery Scan" => (
            node_type.into(),
            trs!(EXPLAIN_SUBQUERY_SCAN).into(),
            NodeKind::OtherScan,
            None,
        ),
        "Function Scan" => (
            node_type.into(),
            trs!(EXPLAIN_FUNCTION_SCAN).into(),
            NodeKind::OtherScan,
            None,
        ),
        "Table Function Scan" => (
            node_type.into(),
            trs!(EXPLAIN_TABLE_FUNCTION_SCAN).into(),
            NodeKind::OtherScan,
            None,
        ),
        "Values Scan" => (
            node_type.into(),
            trs!(EXPLAIN_VALUES_SCAN).into(),
            NodeKind::OtherScan,
            None,
        ),
        "CTE Scan" => (
            node_type.into(),
            trs!(EXPLAIN_CTE_SCAN).into(),
            NodeKind::OtherScan,
            None,
        ),
        "Named Tuplestore Scan" => (
            node_type.into(),
            trs!(EXPLAIN_TEMPORARY_RESULT_SCAN).into(),
            NodeKind::OtherScan,
            None,
        ),
        "WorkTable Scan" => (
            node_type.into(),
            trs!(EXPLAIN_RECURSIVE_WORKTABLE_SCAN).into(),
            NodeKind::OtherScan,
            None,
        ),
        "Foreign Scan" => (
            node_type.into(),
            trs!(EXPLAIN_FOREIGN_TABLE_SCAN).into(),
            NodeKind::OtherScan,
            s("Operation").map(str::to_owned),
        ),
        "Custom Scan" => (
            node_type.into(),
            trs!(EXPLAIN_CUSTOM_SCAN).into(),
            NodeKind::OtherScan,
            s("Custom Plan Provider").map(str::to_owned),
        ),
        "Nested Loop" | "Hash Join" | "Merge Join" => {
            let jt = s("Join Type").unwrap_or("Inner");
            let op = match (node_type, jt) {
                (t, "Inner") => t.to_owned(),
                ("Nested Loop", j) => format!("Nested Loop {j} Join"),
                (t, j) => format!("{} {j} Join", t.trim_end_matches(" Join")),
            };
            let zh = match node_type {
                "Nested Loop" => trs!(EXPLAIN_NESTED_LOOP_JOIN),
                "Hash Join" => trs!(EXPLAIN_HASH_JOIN),
                _ => trs!(EXPLAIN_MERGE_JOIN),
            };
            (op, zh.into(), NodeKind::Join, join_type(jt))
        }
        "Hash" => (
            "Hash".into(),
            trs!(EXPLAIN_BUILD_HASH_TABLE).into(),
            NodeKind::Hash,
            None,
        ),
        "Sort" => (
            node_type.into(),
            trs!(EXPLAIN_SORT_NODE).into(),
            NodeKind::Sort,
            None,
        ),
        "Incremental Sort" => (
            node_type.into(),
            trs!(EXPLAIN_INCREMENTAL_SORT).into(),
            NodeKind::Sort,
            None,
        ),
        "Aggregate" => {
            let strategy = s("Strategy").unwrap_or("Plain");
            let (name, zh) = match strategy {
                "Sorted" => ("GroupAggregate", trs!(EXPLAIN_GROUP_AGGREGATE)),
                "Hashed" => ("HashAggregate", trs!(EXPLAIN_HASH_GROUP_AGGREGATE)),
                "Mixed" => ("MixedAggregate", trs!(EXPLAIN_MIXED_GROUP_AGGREGATE)),
                _ => ("Aggregate", trs!(EXPLAIN_AGGREGATE)),
            };
            let (prefix, zh_prefix) = match s("Partial Mode") {
                Some("Partial") => ("Partial ", trs!(EXPLAIN_PARTIAL)),
                Some("Finalize") => ("Finalize ", trs!(EXPLAIN_FINALIZE)),
                _ => ("", ""),
            };
            (
                format!("{prefix}{name}"),
                format!("{zh_prefix}{zh}"),
                NodeKind::Aggregate,
                None,
            )
        }
        "Group" => (
            node_type.into(),
            trs!(EXPLAIN_GROUP).into(),
            NodeKind::Aggregate,
            None,
        ),
        "WindowAgg" => (
            node_type.into(),
            trs!(EXPLAIN_WINDOW_FUNCTION).into(),
            NodeKind::Aggregate,
            None,
        ),
        "Unique" => (
            node_type.into(),
            trs!(EXPLAIN_DISTINCT).into(),
            NodeKind::Aggregate,
            None,
        ),
        "SetOp" => {
            let cmd = s("Command").unwrap_or("");
            let zh = if cmd.starts_with("Intersect") {
                trs!(EXPLAIN_INTERSECT)
            } else if cmd.starts_with("Except") {
                trs!(EXPLAIN_EXCEPT)
            } else {
                trs!(EXPLAIN_SET_OPERATION)
            };
            (
                format!("SetOp {cmd}").trim().to_owned(),
                zh.into(),
                NodeKind::Combine,
                None,
            )
        }
        "Append" => (
            par("Append"),
            trs!(EXPLAIN_APPEND).into(),
            NodeKind::Combine,
            None,
        ),
        "Merge Append" => (
            node_type.into(),
            trs!(EXPLAIN_MERGE_APPEND).into(),
            NodeKind::Combine,
            None,
        ),
        "Recursive Union" => (
            node_type.into(),
            trs!(EXPLAIN_RECURSIVE_UNION).into(),
            NodeKind::Combine,
            None,
        ),
        "Gather" => (
            node_type.into(),
            trs!(EXPLAIN_GATHER_PARALLEL_RESULTS).into(),
            NodeKind::Combine,
            None,
        ),
        "Gather Merge" => (
            node_type.into(),
            trs!(EXPLAIN_GATHER_PARALLEL_RESULTS_ORDER).into(),
            NodeKind::Combine,
            None,
        ),
        "Limit" => (
            node_type.into(),
            trs!(EXPLAIN_LIMIT).into(),
            NodeKind::Limit,
            None,
        ),
        "Materialize" => (
            node_type.into(),
            trs!(EXPLAIN_MATERIALIZE).into(),
            NodeKind::Materialize,
            None,
        ),
        "Memoize" => (
            node_type.into(),
            trs!(EXPLAIN_RESULT_CACHE).into(),
            NodeKind::Materialize,
            None,
        ),
        "Result" => (
            node_type.into(),
            trs!(EXPLAIN_COMPUTE_RESULT).into(),
            NodeKind::Other,
            None,
        ),
        "ProjectSet" => (
            node_type.into(),
            trs!(EXPLAIN_PROJECT_SET).into(),
            NodeKind::Other,
            None,
        ),
        "LockRows" => (
            node_type.into(),
            trs!(EXPLAIN_LOCK_ROWS).into(),
            NodeKind::Other,
            None,
        ),
        "ModifyTable" => {
            let op = s("Operation").unwrap_or("Modify");
            let zh = match op {
                "Insert" => trs!(EXPLAIN_INSERT),
                "Update" => trs!(EXPLAIN_UPDATE),
                "Delete" => trs!(EXPLAIN_DELETE),
                "Merge" => trs!(EXPLAIN_MERGE),
                _ => trs!(EXPLAIN_MODIFY),
            };
            (op.to_owned(), zh.into(), NodeKind::Modify, None)
        }
        other => (other.to_owned(), other.to_owned(), NodeKind::Other, None),
    }
}

fn join_type(jt: &str) -> Option<String> {
    Some(
        match jt {
            "Inner" => trs!(EXPLAIN_INNER_JOIN),
            "Left" => trs!(EXPLAIN_LEFT_JOIN),
            "Right" => trs!(EXPLAIN_RIGHT_JOIN),
            "Full" => trs!(EXPLAIN_FULL_JOIN),
            "Semi" => trs!(EXPLAIN_SEMI_JOIN_EXISTS),
            "Anti" => trs!(EXPLAIN_ANTI_JOIN_NOT_EXISTS),
            "Right Semi" => trs!(EXPLAIN_RIGHT_SEMI_JOIN),
            "Right Anti" => trs!(EXPLAIN_RIGHT_ANTI_JOIN),
            other => return Some(other.to_owned()),
        }
        .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explain::test_util::*;
    use crate::explain::{issues, IssueKind};

    fn load(name: &str, mode: ExplainMode) -> Plan {
        let text = match name {
            "cte" => include_str!("fixtures/pg_cte_initplan_subplan.json"),
            "parallel" => include_str!("fixtures/pg_parallel.json"),
            "partitions" => include_str!("fixtures/pg_partitions.json"),
            "runtime" => include_str!("fixtures/pg_partitions_runtime.json"),
            "spill" => include_str!("fixtures/pg_hash_spill.json"),
            "estimate" => include_str!("fixtures/pg_estimate.json"),
            _ => unreachable!(),
        };
        let mut plan = parse(text, mode).unwrap();
        issues::detect(&mut plan, None);
        check_tree(&plan);
        plan
    }

    #[test]
    fn cte_initplan_subplan() {
        let plan = load("cte", ExplainMode::Analyze);
        let roles: Vec<&str> = plan
            .nodes
            .iter()
            .filter_map(|n| n.role.as_deref())
            .collect();
        assert!(roles.contains(&"CTE big_spenders"), "{roles:?}");
        assert!(roles.iter().any(|r| r.starts_with("InitPlan")), "{roles:?}");
        assert!(roles.iter().any(|r| r.starts_with("SubPlan")), "{roles:?}");
        let cte_scan = by_op(&plan, "CTE Scan");
        assert_eq!(cte_scan[0].relation.as_deref(), Some("big_spenders"));
        assert_eq!(cte_scan[0].label, "CTE 扫描");
        assert!(plan.summary.planning_ms.is_some() && plan.summary.total_ms.is_some());
        // Every node with a time has a self time no larger than it.
        for n in &plan.nodes {
            if let (Some(t), Some(s)) = (n.time_ms, n.self_ms) {
                assert!(s <= t + 1e-9, "{}: self {s} > total {t}", n.op);
            }
        }
        // Schema comes with VERBOSE; full scans name the table.
        let seq = plan.nodes.iter().find(|n| n.op == "Seq Scan").unwrap();
        assert_eq!(seq.schema.as_deref(), Some("public"));
        assert!(plan
            .summary
            .full_scans
            .iter()
            .any(|t| t.starts_with("public.")));
        assert!(seq.buffers.is_some());
    }

    #[test]
    fn parallel_workers() {
        let plan = load("parallel", ExplainMode::Analyze);
        let gather = &by_op(&plan, "Gather Merge")[0];
        assert_eq!(gather.workers_launched, Some(2.0));
        let scan = &by_op(&plan, "Parallel Seq Scan")[0];
        assert_eq!(scan.label, "并行全表扫描");
        assert_eq!(scan.loops, Some(3.0));
        // Wall clock: three processes side by side, not three times the time.
        let t = scan.time_ms.unwrap();
        let per_loop: f64 = scan
            .props
            .iter()
            .find(|p| p.key == "Actual Total Time")
            .unwrap()
            .value
            .parse()
            .unwrap();
        assert!((t - per_loop).abs() < 1e-6, "{t} vs {per_loop}");
        // Partial / finalize aggregation.
        assert!(plan.nodes.iter().any(|n| n.op.starts_with("Partial")));
        assert!(plan.nodes.iter().any(|n| n.op.starts_with("Finalize")));
        // The work_mem of 64kB made sorts spill.
        assert!(has_issue(&plan, IssueKind::SortSpill));
        assert!(plan.summary.settings.iter().any(|s| s.key == "work_mem"));
    }

    #[test]
    fn append_and_partitions() {
        let plan = load("partitions", ExplainMode::Analyze);
        let append = &by_op(&plan, "Append")[0];
        assert_eq!(append.children.len(), 2);
        let parts: Vec<&str> = append
            .children
            .iter()
            .filter_map(|&c| plan.nodes[c].relation.as_deref())
            .collect();
        assert_eq!(parts, ["events_2025", "events_2026"]);

        let plan = load("runtime", ExplainMode::Analyze);
        let never: Vec<&str> = plan
            .nodes
            .iter()
            .filter(|n| n.never_executed)
            .map(|n| n.op.as_str())
            .collect();
        assert!(never.contains(&"Bitmap Heap Scan"), "{never:?}");
        // Pruned partitions read nothing.
        let skipped = plan
            .nodes
            .iter()
            .find(|n| n.relation.as_deref() == Some("events_2024"))
            .unwrap();
        assert!(skipped.never_executed && skipped.time_ms.is_none());
        assert!(plan.summary.indexes.iter().any(|i| i.contains("kind")));
    }

    #[test]
    fn spills_and_hash_batches() {
        let plan = load("spill", ExplainMode::Analyze);
        assert!(has_issue(&plan, IssueKind::SortSpill));
        assert!(has_issue(&plan, IssueKind::HashBatches));
        let hash = &by_op(&plan, "Hash")[0];
        assert!(hash.batches.unwrap() > 1.0);
        let sort = plan.nodes.iter().find(|n| n.spill.is_some()).unwrap();
        assert!(sort.spill.as_ref().unwrap().contains("磁盘"));
    }

    #[test]
    fn estimate_only() {
        let plan = load("estimate", ExplainMode::Estimate);
        let n = &plan.nodes[0];
        assert_eq!(n.op, "Seq Scan");
        assert!(n.act_rows.is_none() && n.time_ms.is_none() && n.loops.is_none());
        assert!(n.est_rows.unwrap() > 0.0 && n.total_cost.unwrap() > 0.0);
        assert!(n.filter.as_deref().unwrap().contains("total"));
        assert!(plan.summary.rows_read_estimated);
        assert_eq!(plan.summary.total_cost, n.total_cost);
    }

    #[test]
    fn join_names() {
        let mut m = Map::new();
        m.insert("Join Type".into(), "Anti".into());
        let (op, zh, kind, detail) = describe("Hash Join", &m, false);
        assert_eq!(
            (op.as_str(), zh.as_str(), kind),
            ("Hash Anti Join", "哈希连接", NodeKind::Join)
        );
        assert_eq!(detail.as_deref(), Some("反连接（NOT EXISTS）"));
        m.insert("Join Type".into(), "Left".into());
        assert_eq!(
            describe("Nested Loop", &m, false).0,
            "Nested Loop Left Join"
        );
    }

    #[test]
    fn bitmap_scans_read_rows_once() {
        let text = r#"[{"Plan": {"Node Type": "Bitmap Heap Scan", "Relation Name": "orders", "Alias": "orders",
            "Startup Cost": 10.0, "Total Cost": 90.0, "Plan Rows": 7000, "Plan Width": 8,
            "Actual Startup Time": 1.0, "Actual Total Time": 9.0, "Actual Rows": 7200, "Actual Loops": 1,
            "Recheck Cond": "(status = 'new'::text)", "Rows Removed by Index Recheck": 0,
            "Plans": [{"Node Type": "Bitmap Index Scan", "Parent Relationship": "Outer", "Index Name": "orders_status_idx",
              "Startup Cost": 0.0, "Total Cost": 9.0, "Plan Rows": 7000, "Plan Width": 0,
              "Actual Startup Time": 0.5, "Actual Total Time": 0.5, "Actual Rows": 7200, "Actual Loops": 1,
              "Index Cond": "(status = 'new'::text)"}]},
          "Planning Time": 0.1, "Execution Time": 9.5}]"#;
        let plan = parse(text, ExplainMode::Analyze).unwrap();
        assert_eq!(plan.summary.rows_read, Some(7200.0));
        assert_eq!(plan.summary.indexes, ["orders_status_idx"]);
    }
}
