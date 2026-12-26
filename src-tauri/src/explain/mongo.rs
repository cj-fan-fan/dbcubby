//! MongoDB `explain` of find / aggregate, three shapes:
//!
//! - classic (`explainVersion` 1): `queryPlanner.winningPlan` and, with `executionStats`,
//!   `executionStages`: the same stage tree (`COLLSCAN`, `IXSCAN`, `FETCH`, `SORT`…) with
//!   `nReturned`, `docsExamined`, `keysExamined`.
//! - slot-based engine (`explainVersion` 2): the tree to show is `winningPlan.queryPlan`; the
//!   numbers are on a lower-level tree (`scan`, `ixseek`, `nlj`…) tied to it by `planNodeId`.
//! - an aggregation the query layer could not take whole: `stages`, a `$cursor` (one of the
//!   above) and the pipeline stages after it (`$lookup`, `$group`…), each with its own counts.
//!
//! The text is relaxed extended JSON, so plain numbers stay numbers.

use serde_json::{Map, Value};

use super::{
    fmt_num, json_text, num, ExplainMode, IndexSuggestion, NodeKind, Plan, PlanFormat, PlanNode,
};
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};

fn bad(e: impl std::fmt::Display) -> DbError {
    DbError::internal(tr!(EXPLAIN_CANT_READ_PLAN_MONGODB_RETURNED, e))
}

pub fn parse(text: &str, mode: ExplainMode) -> DbResult<Plan> {
    let v: Value = serde_json::from_str(text.trim()).map_err(bad)?;
    let root = v
        .as_object()
        .ok_or_else(|| bad(trs!(EXPLAIN_NOT_DOCUMENT)))?;
    let mut plan = Plan::new(DbKind::Mongodb, mode, PlanFormat::Mongo);
    plan.raw = serde_json::to_string_pretty(&v).unwrap_or_else(|_| text.to_owned());
    if let Some(version) = root
        .get("serverInfo")
        .and_then(|s| s.get("version"))
        .and_then(Value::as_str)
    {
        plan.server_version = version.to_owned();
    }
    let (mut docs, mut keys) = (None::<f64>, None::<f64>);
    let add = |slot: &mut Option<f64>, v: Option<f64>| {
        if let Some(v) = v {
            *slot = Some(slot.unwrap_or(0.0) + v);
        }
    };
    if let Some(Value::Array(stages)) = root.get("stages") {
        // Pipeline: the last stage is the top of the tree, `$cursor` the bottom.
        let mut parent = None;
        for s in stages.iter().rev().filter_map(Value::as_object) {
            if let Some(Value::Object(cursor)) = s.get("$cursor") {
                let stats = cursor.get("executionStats");
                add(
                    &mut docs,
                    stats.and_then(|s| num(s.get("totalDocsExamined"))),
                );
                add(
                    &mut keys,
                    stats.and_then(|s| num(s.get("totalKeysExamined"))),
                );
                if let Some(t) = stats.and_then(|s| num(s.get("executionTimeMillis"))) {
                    plan.summary.total_ms = Some(plan.summary.total_ms.unwrap_or(0.0).max(t));
                }
                query(&mut plan, parent, cursor);
                break;
            }
            let id = pipeline_stage(&mut plan, parent, s);
            add(&mut docs, num(s.get("totalDocsExamined")));
            add(&mut keys, num(s.get("totalKeysExamined")));
            if parent.is_none() {
                plan.summary.total_ms = num(s.get("executionTimeMillisEstimate"));
                plan.summary.rows_out = num(s.get("nReturned"));
            }
            parent = Some(id);
        }
    } else {
        let stats = root.get("executionStats");
        docs = stats.and_then(|s| num(s.get("totalDocsExamined")));
        keys = stats.and_then(|s| num(s.get("totalKeysExamined")));
        plan.summary.total_ms = stats.and_then(|s| num(s.get("executionTimeMillis")));
        plan.summary.rows_out = stats.and_then(|s| num(s.get("nReturned")));
        query(&mut plan, None, root);
    }
    if plan.nodes.is_empty() {
        return Err(bad(trs!(EXPLAIN_NO_QUERYPLANNER)));
    }
    plan.summary.docs_examined = docs;
    plan.summary.keys_examined = keys;
    plan.summary.rows_read = docs;
    if plan.summary.rows_out.is_none() {
        plan.summary.rows_out = plan.roots.first().and_then(|&r| plan.nodes[r].act_rows);
    }
    plan.compute_self();
    plan.summarize_nodes();
    Ok(plan)
}

/// A `queryPlanner` (+ `executionStats`) document: the find, or an aggregation's `$cursor`.
fn query(plan: &mut Plan, parent: Option<usize>, q: &Map<String, Value>) {
    let Some(planner) = q.get("queryPlanner").and_then(Value::as_object) else {
        return;
    };
    let Some(winning) = planner.get("winningPlan").and_then(Value::as_object) else {
        return;
    };
    let rejected = planner
        .get("rejectedPlans")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if rejected > 0 {
        plan.notes.push(tr!(
            EXPLAIN_MONGODB_COMPARED_PLANS_COUNT_CANDIDATE,
            plans_count = rejected + 1
        ));
    }
    let exec = q
        .get("executionStats")
        .and_then(|s| s.get("executionStages"))
        .and_then(Value::as_object);
    if let Some(Value::Object(qp)) = winning.get("queryPlan") {
        // Slot-based engine: numbers from the stages with the same planNodeId.
        let mut stats: Vec<(i64, SbeStats)> = Vec::new();
        if let Some(e) = exec {
            sbe_collect(e, &mut stats);
        }
        classic(plan, parent, qp, Some(&stats));
    } else if let Some(e) = exec {
        classic(plan, parent, e, None);
    } else {
        classic(plan, parent, winning, None);
    }
}

#[derive(Default, Clone)]
struct SbeStats {
    returned: Option<f64>,
    ms: Option<f64>,
    docs: f64,
    keys: f64,
    any_docs: bool,
    any_keys: bool,
    used_disk: bool,
    spills: f64,
}

const CHILD_KEYS: &[&str] = &[
    "inputStage",
    "outerStage",
    "innerStage",
    "thenStage",
    "elseStage",
];

fn sbe_collect(s: &Map<String, Value>, out: &mut Vec<(i64, SbeStats)>) {
    if let Some(id) = s.get("planNodeId").and_then(Value::as_i64) {
        let i = match out.iter().position(|(k, _)| *k == id) {
            Some(i) => i,
            None => {
                // The first stage met with this id is the top one: its rows and time are the node's.
                out.push((
                    id,
                    SbeStats {
                        returned: num(s.get("nReturned")),
                        ms: num(s.get("executionTimeMillisEstimate")),
                        ..Default::default()
                    },
                ));
                out.len() - 1
            }
        };
        let st = &mut out[i].1;
        let stage = s.get("stage").and_then(Value::as_str).unwrap_or("");
        if let Some(k) = num(s.get("keysExamined")) {
            st.keys += k;
            st.any_keys = true;
        }
        if matches!(stage, "scan" | "fetch" | "seek") {
            if let Some(r) = num(s.get("numReads")) {
                st.docs += r;
                st.any_docs = true;
            }
        }
        st.used_disk |= s.get("usedDisk").and_then(Value::as_bool) == Some(true);
        st.spills += num(s.get("spills")).unwrap_or(0.0);
    }
    for k in CHILD_KEYS {
        if let Some(Value::Object(c)) = s.get(*k) {
            sbe_collect(c, out);
        }
    }
    if let Some(Value::Array(list)) = s.get("inputStages") {
        for c in list.iter().filter_map(Value::as_object) {
            sbe_collect(c, out);
        }
    }
}

/// A classic stage (or an SBE query-plan node with `sbe` numbers) and its inputs.
fn classic(
    plan: &mut Plan,
    parent: Option<usize>,
    s: &Map<String, Value>,
    sbe: Option<&[(i64, SbeStats)]>,
) -> usize {
    let stage = s.get("stage").and_then(Value::as_str).unwrap_or("?");
    let mut n = PlanNode::new(stage);
    let (label, kind) = stage_label(stage);
    n.label = label.to_owned();
    n.kind = kind;
    if let Some(ns) = s.get("nss").and_then(Value::as_str) {
        let (db, coll) = ns.split_once('.').unwrap_or(("", ns));
        n.schema = Some(db.to_owned()).filter(|d| !d.is_empty());
        n.relation = Some(coll.to_owned());
    }
    n.index = s
        .get("indexName")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(f) = s.get("filter") {
        if f.as_object().is_some_and(|m| !m.is_empty()) {
            n.filter = Some(f.to_string());
        }
    }
    for (key, zh) in [
        ("keyPattern", &crate::i18n::msg::EXPLAIN_INDEX_KEY),
        ("indexBounds", &crate::i18n::msg::EXPLAIN_INDEX_RANGE),
        ("sortPattern", &crate::i18n::msg::EXPLAIN_SORT_KEY),
        ("transformBy", &crate::i18n::msg::EXPLAIN_PROJECTION),
        ("limitAmount", &crate::i18n::msg::EXPLAIN_LIMIT_NODE),
        ("skipAmount", &crate::i18n::msg::EXPLAIN_SKIP),
        ("localField", &crate::i18n::msg::EXPLAIN_LOCAL_FIELD),
        ("foreignField", &crate::i18n::msg::EXPLAIN_FOREIGN_FIELD),
        ("asField", &crate::i18n::msg::EXPLAIN_AS_FIELD),
        ("strategy", &crate::i18n::msg::EXPLAIN_LOOKUP_STRATEGY),
    ] {
        if let Some(v) = s.get(key) {
            n.condition(
                zh,
                if v.is_object() || v.is_array() {
                    v.to_string()
                } else {
                    json_text(v)
                },
            );
        }
    }
    if stage == "EQ_LOOKUP" {
        if let Some(fc) = s.get("foreignCollection").and_then(Value::as_str) {
            let (db, coll) = fc.split_once('.').unwrap_or(("", fc));
            n.schema = Some(db.to_owned()).filter(|d| !d.is_empty());
            n.relation = Some(coll.to_owned());
        }
        let strategy = s.get("strategy").and_then(Value::as_str).unwrap_or("");
        n.detail = Some(match strategy {
            "IndexedLoopJoin" => trs!(EXPLAIN_LOOK_UP_ONE_ONE_FOREIGN).to_owned(),
            "HashJoin" => trs!(EXPLAIN_READ_WHOLE_FOREIGN_COLLECTION_INTO).to_owned(),
            "NestedLoopJoin" => trs!(EXPLAIN_SCAN_FOREIGN_COLLECTION_ONCE_PER).to_owned(),
            "DynamicIndexedLoopJoin" => trs!(EXPLAIN_DECIDE_RUN_TIME_WHETHER_USE).to_owned(),
            other => other.to_owned(),
        });
    }
    if stage == "SORT" && s.get("type").and_then(Value::as_str) == Some("simple") {
        n.detail = Some(trs!(EXPLAIN_MEMORY_SORT).into());
    }
    if let Some(dir) = s.get("direction").and_then(Value::as_str) {
        if dir == "backward" {
            n.detail = Some(trs!(EXPLAIN_BACKWARD_SCAN).into());
        }
    }
    // Numbers: classic stages carry them; SBE ones come from the matching planNodeId.
    match (sbe, s.get("planNodeId").and_then(Value::as_i64)) {
        (Some(stats), Some(id)) => {
            if let Some((_, st)) = stats.iter().find(|(k, _)| *k == id) {
                n.act_rows = st.returned;
                n.time_ms = st.ms;
                n.loops = st.returned.map(|_| 1.0);
                if st.any_docs && (n.kind == NodeKind::FullScan || stage == "FETCH") {
                    n.docs_examined = Some(st.docs);
                }
                if st.any_keys && n.kind.is_scan() {
                    n.keys_examined = Some(st.keys);
                }
                if st.used_disk {
                    n.spill = Some(tr!(EXPLAIN_SPILLED_DISK_SPILLS, spills = fmt_num(st.spills)));
                }
            }
        }
        _ => {
            n.act_rows = num(s.get("nReturned"));
            n.loops = n.act_rows.map(|_| 1.0);
            n.time_ms = num(s.get("executionTimeMillisEstimate"));
            n.docs_examined = num(s.get("docsExamined"));
            n.keys_examined = num(s.get("keysExamined"));
            if s.get("usedDisk").and_then(Value::as_bool) == Some(true) {
                n.spill = Some(tr!(
                    EXPLAIN_SPILLED_DISK_SPILLS,
                    spills = num(s.get("spills"))
                        .map(fmt_num)
                        .unwrap_or_else(|| "?".into())
                ));
            }
        }
    }
    if let (Some(d), Some(r), true) = (n.docs_examined, n.act_rows, n.filter.is_some()) {
        n.removed_rows = Some((d - r).max(0.0));
    }
    for (k, v) in s {
        if CHILD_KEYS.contains(&k.as_str()) || k == "inputStages" || k == "stage" {
            continue;
        }
        n.prop(
            k.clone(),
            if v.is_object() || v.is_array() {
                v.to_string()
            } else {
                json_text(v)
            },
        );
    }
    let id = plan.push(parent, n);
    for k in ["inputStage", "thenStage", "elseStage"] {
        if let Some(Value::Object(c)) = s.get(k) {
            classic(plan, Some(id), c, sbe);
        }
    }
    if let Some(Value::Array(list)) = s.get("inputStages") {
        for c in list.iter().filter_map(Value::as_object) {
            classic(plan, Some(id), c, sbe);
        }
    }
    if let Some(Value::Array(shards)) = s.get("shards") {
        for sh in shards.iter().filter_map(Value::as_object) {
            let name = sh.get("shardName").and_then(Value::as_str).unwrap_or("?");
            let top = sh
                .get("executionStages")
                .or_else(|| sh.get("winningPlan"))
                .and_then(Value::as_object);
            if let Some(t) = top {
                let t = t.get("queryPlan").and_then(Value::as_object).unwrap_or(t);
                let c = classic(plan, Some(id), t, None);
                plan.nodes[c].role = Some(tr!(EXPLAIN_SHARD_NAME, name));
            }
        }
    }
    // A covered projection reads only the index.
    if stage == "PROJECTION_COVERED" {
        for &c in &plan.nodes[id].children.clone() {
            if plan.nodes[c].kind == NodeKind::IndexScan {
                plan.nodes[c].kind = NodeKind::IndexOnlyScan;
            }
        }
    }
    id
}

fn stage_label(stage: &str) -> (&'static str, NodeKind) {
    match stage {
        "COLLSCAN" => (trs!(EXPLAIN_FULL_COLLECTION_SCAN), NodeKind::FullScan),
        "IXSCAN" => (trs!(EXPLAIN_INDEX_SCAN), NodeKind::IndexScan),
        "EXPRESS_IXSCAN" => (trs!(EXPLAIN_FAST_INDEX_LOOKUP), NodeKind::IndexScan),
        "IDHACK" | "EXPRESS_IDHACK" => (trs!(EXPLAIN_LOOK_UP_ID), NodeKind::IndexScan),
        "EXPRESS_CLUSTERED_IXSCAN" | "CLUSTERED_IXSCAN" => {
            (trs!(EXPLAIN_CLUSTERED_INDEX_SCAN), NodeKind::IndexScan)
        }
        "COUNT_SCAN" => (trs!(EXPLAIN_INDEX_COUNT), NodeKind::IndexOnlyScan),
        "DISTINCT_SCAN" => (trs!(EXPLAIN_INDEX_DISTINCT_SCAN), NodeKind::IndexOnlyScan),
        "FETCH" => (trs!(EXPLAIN_FETCH_DOCUMENTS), NodeKind::Other),
        "SORT" => (trs!(EXPLAIN_SORT_NODE), NodeKind::Sort),
        "SORT_KEY_GENERATOR" => (trs!(EXPLAIN_GENERATE_SORT_KEYS), NodeKind::Sort),
        "SORT_MERGE" => (trs!(EXPLAIN_MERGE_SORTED_RESULTS), NodeKind::Combine),
        "LIMIT" => (trs!(EXPLAIN_LIMIT_COUNT), NodeKind::Limit),
        "SKIP" => (trs!(EXPLAIN_SKIP), NodeKind::Limit),
        "PROJECTION_SIMPLE" | "PROJECTION_DEFAULT" => (trs!(EXPLAIN_PROJECTION), NodeKind::Other),
        "PROJECTION_COVERED" => (trs!(EXPLAIN_PROJECTION_INDEX_ONLY), NodeKind::Other),
        "OR" => (trs!(EXPLAIN_MERGE_BRANCHES), NodeKind::Combine),
        "AND_HASH" | "AND_SORTED" => (trs!(EXPLAIN_INDEX_INTERSECTION), NodeKind::Combine),
        "SHARD_MERGE" => (trs!(EXPLAIN_MERGE_SHARDS), NodeKind::Combine),
        "SHARDING_FILTER" => (trs!(EXPLAIN_FILTER_ORPHAN_DOCUMENTS), NodeKind::Filter),
        "SINGLE_SHARD" => (trs!(EXPLAIN_SINGLE_SHARD), NodeKind::Combine),
        "TEXT" | "TEXT_MATCH" | "TEXT_OR" => (trs!(EXPLAIN_FULL_TEXT_SEARCH), NodeKind::IndexScan),
        "GEO_NEAR_2D" | "GEO_NEAR_2DSPHERE" => (trs!(EXPLAIN_GEO_SEARCH), NodeKind::IndexScan),
        "COUNT" | "RECORD_STORE_FAST_COUNT" => (trs!(EXPLAIN_COUNT), NodeKind::Aggregate),
        "GROUP" => (trs!(EXPLAIN_GROUP), NodeKind::Aggregate),
        "EQ_LOOKUP" => (trs!(EXPLAIN_LOOKUP_LOOKUP), NodeKind::Join),
        "UNWIND" => (trs!(EXPLAIN_UNWIND), NodeKind::Other),
        "MATCH" => (trs!(EXPLAIN_FILTER), NodeKind::Filter),
        "EOF" => (trs!(EXPLAIN_NO_RESULTS), NodeKind::Other),
        "CACHED_PLAN" => (trs!(EXPLAIN_CACHED_PLAN), NodeKind::Other),
        "MULTI_PLAN" => (trs!(EXPLAIN_COMPARE_SEVERAL_PLANS), NodeKind::Other),
        "SUBPLAN" => (trs!(EXPLAIN_PLAN_EACH_BRANCH_SEPARATELY), NodeKind::Combine),
        "UPDATE" => (trs!(EXPLAIN_UPDATE), NodeKind::Modify),
        "DELETE" | "BATCHED_DELETE" => (trs!(EXPLAIN_DELETE), NodeKind::Modify),
        "QUEUED_DATA" | "MOCK" => (trs!(EXPLAIN_DATA), NodeKind::OtherScan),
        _ => (trs!(EXPLAIN_STAGE), NodeKind::Other),
    }
}

/// A pipeline stage after `$cursor`: `{"$lookup": {…}, "nReturned": …, "totalDocsExamined": …}`.
fn pipeline_stage(plan: &mut Plan, parent: Option<usize>, s: &Map<String, Value>) -> usize {
    let (name, spec) = s
        .iter()
        .find(|(k, _)| k.starts_with('$'))
        .map(|(k, v)| (k.as_str(), v))
        .unwrap_or(("?", &Value::Null));
    let mut n = PlanNode::new(name);
    let (label, kind) = match name {
        "$lookup" => (trs!(EXPLAIN_LOOKUP), NodeKind::Join),
        "$graphLookup" => (trs!(EXPLAIN_RECURSIVE_LOOKUP), NodeKind::Join),
        "$group" => (trs!(EXPLAIN_GROUP), NodeKind::Aggregate),
        "$bucket" | "$bucketAuto" => (trs!(EXPLAIN_BUCKET), NodeKind::Aggregate),
        "$sortByCount" | "$count" => (trs!(EXPLAIN_COUNT), NodeKind::Aggregate),
        "$sort" => (trs!(EXPLAIN_SORT_NODE), NodeKind::Sort),
        "$match" => (trs!(EXPLAIN_FILTER), NodeKind::Filter),
        "$unwind" => (trs!(EXPLAIN_UNWIND), NodeKind::Other),
        "$project" | "$addFields" | "$set" | "$unset" | "$replaceRoot" | "$replaceWith" => {
            (trs!(EXPLAIN_PROJECTION), NodeKind::Other)
        }
        "$limit" => (trs!(EXPLAIN_LIMIT_COUNT), NodeKind::Limit),
        "$skip" => (trs!(EXPLAIN_SKIP), NodeKind::Limit),
        "$facet" => (trs!(EXPLAIN_FACET), NodeKind::Combine),
        "$unionWith" => (
            trs!(EXPLAIN_MERGE_INTO_ANOTHER_COLLECTION),
            NodeKind::Combine,
        ),
        "$setWindowFields" => (trs!(EXPLAIN_WINDOW_COMPUTATION), NodeKind::Aggregate),
        "$sample" => (trs!(EXPLAIN_RANDOM_SAMPLE), NodeKind::Other),
        "$out" | "$merge" => (trs!(EXPLAIN_WRITE_COLLECTION), NodeKind::Modify),
        _ => (trs!(EXPLAIN_STAGE), NodeKind::Other),
    };
    n.label = format!("{label} {name}");
    n.kind = kind;
    if let Some(m) = spec.as_object() {
        if name == "$lookup" || name == "$graphLookup" || name == "$unionWith" {
            n.relation = m
                .get("from")
                .or_else(|| m.get("coll"))
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        for (key, zh) in [
            ("localField", &crate::i18n::msg::EXPLAIN_LOCAL_FIELD),
            ("foreignField", &crate::i18n::msg::EXPLAIN_FOREIGN_FIELD),
            ("as", &crate::i18n::msg::EXPLAIN_AS_FIELD),
            ("sortKey", &crate::i18n::msg::EXPLAIN_SORT_KEY),
            ("_id", &crate::i18n::msg::EXPLAIN_GROUP_KEY),
        ] {
            if let Some(v) = m.get(key) {
                n.condition(
                    zh,
                    if v.is_object() || v.is_array() {
                        v.to_string()
                    } else {
                        json_text(v)
                    },
                );
            }
        }
        if name == "$match" {
            n.filter = Some(spec.to_string());
        }
    } else if !spec.is_null() {
        n.condition(&crate::i18n::msg::EXPLAIN_ARGUMENTS, json_text(spec));
    }
    n.act_rows = num(s.get("nReturned"));
    n.loops = n.act_rows.map(|_| 1.0);
    n.time_ms = num(s.get("executionTimeMillisEstimate"));
    n.docs_examined = num(s.get("totalDocsExamined"));
    n.keys_examined = num(s.get("totalKeysExamined"));
    if s.get("usedDisk").and_then(Value::as_bool) == Some(true) {
        n.spill = Some(tr!(
            EXPLAIN_SPILLED_DISK_SPILLS,
            spills = num(s.get("spills"))
                .map(fmt_num)
                .unwrap_or_else(|| "?".into())
        ));
    }
    if let Some(scans) = num(s.get("collectionScans")) {
        n.condition(&crate::i18n::msg::EXPLAIN_FOREIGN_SCANS, fmt_num(scans));
    }
    if let Some(Value::Array(ix)) = s.get("indexesUsed") {
        if let Some(first) = ix.first().and_then(Value::as_str) {
            n.index = Some(first.to_owned());
        }
    }
    for (k, v) in s {
        n.prop(
            k.clone(),
            if v.is_object() || v.is_array() {
                v.to_string()
            } else {
                json_text(v)
            },
        );
    }
    plan.push(parent, n)
}

/// Whether `$lookup` (or `EQ_LOOKUP`) read the other collection whole.
pub fn lookup_scans(n: &PlanNode) -> bool {
    match n.op.as_str() {
        "$lookup" => n
            .conditions
            .iter()
            .any(|c| c.id == crate::i18n::msg::EXPLAIN_FOREIGN_SCANS.key && c.value != "0"),
        "EQ_LOOKUP" => n.conditions.iter().any(|c| {
            c.id == crate::i18n::msg::EXPLAIN_LOOKUP_STRATEGY.key
                && (c.value == "HashJoin" || c.value == "NestedLoopJoin")
        }),
        _ => false,
    }
}

/// Fields compared in a query filter: (field, equality?). `$or` / `$expr` / `$ne` are skipped:
/// a plain index does not serve them well.
fn filter_fields(f: &Value, out: &mut Vec<(String, bool)>) {
    let Some(m) = f.as_object() else { return };
    for (k, v) in m {
        if k == "$and" {
            if let Some(list) = v.as_array() {
                for c in list {
                    filter_fields(c, out);
                }
            }
            continue;
        }
        if k.starts_with('$') {
            continue;
        }
        let eq = match v.as_object() {
            Some(ops) if ops.keys().any(|o| o.starts_with('$')) => {
                if ops.keys().any(|o| o == "$eq" || o == "$in") {
                    Some(true)
                } else if ops
                    .keys()
                    .any(|o| matches!(o.as_str(), "$gt" | "$gte" | "$lt" | "$lte" | "$regex"))
                {
                    Some(false)
                } else {
                    None
                }
            }
            _ => Some(true),
        };
        if let Some(eq) = eq {
            if !out.iter().any(|(f, _)| f == k) {
                out.push((k.clone(), eq));
            }
        }
    }
}

/// Sort keys above `id`: the nearest `SORT` / `$sort`.
fn sort_above(plan: &Plan, id: usize) -> Vec<(String, i64)> {
    let mut p = plan.nodes[id].parent;
    while let Some(i) = p {
        let n = &plan.nodes[i];
        if n.op == "SORT" || n.op == "$sort" {
            if let Some(c) = n
                .conditions
                .iter()
                .find(|c| c.id == crate::i18n::msg::EXPLAIN_SORT_KEY.key)
            {
                if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&c.value) {
                    return m
                        .iter()
                        .map(|(k, v)| (k.clone(), v.as_i64().unwrap_or(1)))
                        .collect();
                }
            }
        }
        if n.kind == NodeKind::Aggregate || n.kind == NodeKind::Join {
            break;
        }
        p = n.parent;
    }
    Vec::new()
}

/// An index that may serve `id` (a `COLLSCAN`, a `FETCH` reading too many documents, a
/// `$lookup` scanning the other collection): equality fields, then sort, then ranges.
pub fn suggest_index(plan: &Plan, id: usize) -> Option<IndexSuggestion> {
    let n = &plan.nodes[id];
    let mut keys: Vec<(String, i64)> = Vec::new();
    let coll;
    if n.op == "$lookup" || n.op == "EQ_LOOKUP" {
        coll = n.relation.clone()?;
        let field = n
            .conditions
            .iter()
            .find(|c| c.id == crate::i18n::msg::EXPLAIN_FOREIGN_FIELD.key)?
            .value
            .clone();
        keys.push((field, 1));
    } else {
        coll = n.relation.clone().or_else(|| {
            n.children
                .iter()
                .find_map(|&c| plan.nodes[c].relation.clone())
        })?;
        let mut fields = Vec::new();
        // FETCH over an index: what the index already covers comes first.
        for &c in &n.children {
            if let Some(kp) = plan.nodes[c]
                .conditions
                .iter()
                .find(|c| c.id == crate::i18n::msg::EXPLAIN_INDEX_KEY.key)
            {
                if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&kp.value) {
                    fields.extend(m.keys().map(|k| (k.clone(), true)));
                }
            }
        }
        if let Some(f) = &n.filter {
            if let Ok(v) = serde_json::from_str::<Value>(f) {
                filter_fields(&v, &mut fields);
            }
        }
        for (f, _) in fields.iter().filter(|(_, eq)| *eq) {
            keys.push((f.clone(), 1));
        }
        for (f, dir) in sort_above(plan, id) {
            if !keys.iter().any(|(k, _)| *k == f) {
                keys.push((f, dir));
            }
        }
        for (f, _) in fields.iter().filter(|(_, eq)| !*eq) {
            if !keys.iter().any(|(k, _)| k == f) {
                keys.push((f.clone(), 1));
            }
        }
    }
    if keys.is_empty() || keys.iter().all(|(k, _)| k == "_id") {
        return None;
    }
    let spec = keys
        .iter()
        .map(|(k, d)| format!("{}: {d}", js_key(k)))
        .collect::<Vec<_>>()
        .join(", ");
    let target = if coll.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !coll.starts_with(|c: char| c.is_ascii_digit())
    {
        format!("db.{coll}")
    } else {
        format!(
            "db.getCollection({})",
            serde_json::to_string(&coll).unwrap_or_default()
        )
    };
    Some(IndexSuggestion {
        schema: n.schema.clone(),
        table: coll,
        columns: keys.iter().map(|(k, _)| k.clone()).collect(),
        statement: Some(format!("{target}.createIndex({{ {spec} }})")),
    })
}

fn js_key(k: &str) -> String {
    if !k.is_empty()
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        && !k.starts_with(|c: char| c.is_ascii_digit())
    {
        k.to_owned()
    } else {
        serde_json::to_string(k).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explain::test_util::*;
    use crate::explain::{issues, IssueKind};

    fn plan(text: &str, mode: ExplainMode) -> Plan {
        let mut p = parse(text, mode).unwrap();
        issues::detect(&mut p, None);
        check_tree(&p);
        p
    }

    #[test]
    fn find_collscan() {
        let p = plan(
            include_str!("fixtures/mongo_find_collscan.json"),
            ExplainMode::Analyze,
        );
        let ops: Vec<&str> = p.walk().iter().map(|&i| p.nodes[i].op.as_str()).collect();
        assert_eq!(ops, ["SORT", "COLLSCAN"]);
        let scan = &p.nodes[1];
        assert_eq!(
            (scan.kind, scan.relation.as_deref(), scan.schema.as_deref()),
            (NodeKind::FullScan, Some("orders"), Some("shop"))
        );
        assert_eq!(
            (scan.docs_examined, scan.act_rows),
            (Some(5000.0), Some(1226.0))
        );
        assert_eq!(scan.removed_rows, Some(3774.0));
        assert_eq!(p.summary.docs_examined, Some(5000.0));
        assert_eq!(p.summary.rows_out, Some(20.0));
        assert_eq!(p.summary.full_scans, ["shop.orders"]);
        let fs = p
            .issues
            .iter()
            .find(|i| i.kind == IssueKind::FullScan)
            .unwrap();
        let ix = fs.index.as_ref().unwrap();
        // Equality, sort, range.
        assert_eq!(ix.columns, ["currency", "orderedAt", "total"]);
        assert_eq!(
            ix.statement.as_deref(),
            Some("db.orders.createIndex({ currency: 1, orderedAt: -1, total: 1 })")
        );
        assert!(
            !has_issue(&p, IssueKind::DocsExamined),
            "folded into the full scan"
        );
    }

    #[test]
    fn find_ixscan_reads_too_many() {
        let p = plan(
            include_str!("fixtures/mongo_find_ixscan.json"),
            ExplainMode::Analyze,
        );
        let ops: Vec<&str> = p.walk().iter().map(|&i| p.nodes[i].op.as_str()).collect();
        assert_eq!(ops, ["SORT", "FETCH", "IXSCAN"]);
        assert_eq!(p.summary.indexes, ["status_1"]);
        assert!(p.summary.full_scans.is_empty());
        assert_eq!(p.nodes[2].keys_examined, Some(852.0));
        let d = p
            .issues
            .iter()
            .find(|i| i.kind == IssueKind::DocsExamined)
            .expect("852 read for 10");
        assert_eq!(d.index.as_ref().unwrap().columns, ["status", "total"]);
        assert!(!has_issue(&p, IssueKind::FullScan));
    }

    #[test]
    fn planner_only() {
        let p = plan(
            include_str!("fixtures/mongo_find_planner.json"),
            ExplainMode::Estimate,
        );
        assert_eq!(p.nodes.len(), 2);
        assert!(p.nodes.iter().all(|n| n.act_rows.is_none()));
        assert_eq!(p.summary.indexes, ["status_1"]);
    }

    #[test]
    fn aggregate_with_lookup_stages() {
        let p = plan(
            include_str!("fixtures/mongo_agg_lookup.json"),
            ExplainMode::Analyze,
        );
        let ops: Vec<&str> = p.walk().iter().map(|&i| p.nodes[i].op.as_str()).collect();
        assert_eq!(
            ops,
            [
                "$sort",
                "$group",
                "$lookup",
                "PROJECTION_SIMPLE",
                "COLLSCAN"
            ]
        );
        let lookup = &p.nodes[2];
        assert_eq!(
            (lookup.kind, lookup.relation.as_deref()),
            (NodeKind::Join, Some("customers"))
        );
        assert_eq!(lookup.docs_examined, Some(4114.0));
        assert!(!lookup_scans(lookup));
        assert_eq!(p.summary.docs_examined, Some(5000.0 + 4114.0));
        assert_eq!(p.summary.rows_out, Some(1.0));
        assert!(has_issue(&p, IssueKind::FullScan));
        // $group makes few rows out of many: that is not "read too many".
        assert!(!has_issue(&p, IssueKind::DocsExamined));
    }

    #[test]
    fn slot_based_plans() {
        let p = plan(
            include_str!("fixtures/mongo_agg_sbe.json"),
            ExplainMode::Analyze,
        );
        let ops: Vec<&str> = p.walk().iter().map(|&i| p.nodes[i].op.as_str()).collect();
        assert_eq!(ops, ["GROUP", "FETCH", "IXSCAN"]);
        assert_eq!(p.nodes[0].act_rows, Some(4.0));
        assert_eq!(
            (p.nodes[1].act_rows, p.nodes[1].docs_examined),
            (Some(852.0), Some(852.0))
        );
        assert_eq!(p.nodes[2].keys_examined, Some(852.0));

        let p = plan(
            include_str!("fixtures/mongo_agg_lookup_sbe.json"),
            ExplainMode::Analyze,
        );
        let ops: Vec<&str> = p.walk().iter().map(|&i| p.nodes[i].op.as_str()).collect();
        assert_eq!(ops, ["EQ_LOOKUP", "LIMIT", "COLLSCAN"]);
        let l = &p.nodes[0];
        assert_eq!(
            (l.relation.as_deref(), l.index.as_deref(), l.act_rows),
            (Some("customers"), Some("email_1"), Some(50.0))
        );
        assert_eq!(p.nodes[2].docs_examined, Some(50.0));
        assert!(!lookup_scans(l));
    }

    #[test]
    fn lookup_without_index() {
        let mut n = PlanNode::new("$lookup");
        n.relation = Some("customers".into());
        n.condition(&crate::i18n::msg::EXPLAIN_FOREIGN_FIELD, "email");
        n.condition(&crate::i18n::msg::EXPLAIN_FOREIGN_SCANS, "4113");
        let mut p = Plan::new(DbKind::Mongodb, ExplainMode::Analyze, PlanFormat::Mongo);
        p.push(None, n);
        assert!(lookup_scans(&p.nodes[0]));
        let ix = suggest_index(&p, 0).unwrap();
        assert_eq!(
            ix.statement.as_deref(),
            Some("db.customers.createIndex({ email: 1 })")
        );
    }

    #[test]
    fn conditions_match_whatever_the_language_when_read() {
        // Worded in Chinese, read after a switch to English (a plan is built, then awaits run
        // before it is checked): still found, by id.
        use crate::i18n::{with_lang, Lang};
        let mut n = PlanNode::new("$lookup");
        n.relation = Some("customers".into());
        with_lang(Lang::Zh, || {
            n.condition(&crate::i18n::msg::EXPLAIN_FOREIGN_FIELD, "email");
            n.condition(&crate::i18n::msg::EXPLAIN_FOREIGN_SCANS, "4113");
        });
        assert_eq!(n.conditions[0].key, "外部字段");
        let mut p = Plan::new(DbKind::Mongodb, ExplainMode::Analyze, PlanFormat::Mongo);
        p.push(None, n);
        with_lang(Lang::En, || {
            assert!(lookup_scans(&p.nodes[0]));
            assert_eq!(
                p.nodes[0].condition_value(&crate::i18n::msg::EXPLAIN_FOREIGN_FIELD),
                Some("email")
            );
            let ix = suggest_index(&p, 0).unwrap();
            assert_eq!(ix.columns, ["email"]);
        });
    }
}
