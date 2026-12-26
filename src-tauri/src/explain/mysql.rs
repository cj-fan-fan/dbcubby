//! MySQL plans, four ways, into one tree:
//!
//! - `EXPLAIN FORMAT=JSON` (version 1, every server since 5.6): query blocks, ordering /
//!   grouping operations, nested loops of tables with `access_type` (`ALL` = full scan),
//!   `using_filesort`, `using_temporary_table`. Table names are aliases; `SHOW WARNINGS` after
//!   the EXPLAIN gives the rewritten query with `` `db`.`table` `alias` ``, which maps them back
//!   ([`aliases_from_note`]).
//! - `EXPLAIN ANALYZE FORMAT=JSON` with `explain_json_format_version = 2` (8.3+): the iterator
//!   tree with estimates and actuals, real table and schema names. Best to read.
//! - `EXPLAIN ANALYZE` TREE text (8.0.18–8.2): the same tree as indented lines.
//! - tabular `EXPLAIN` (servers without JSON): kept as a table; its rows still become nodes so
//!   the problem finder sees `type=ALL`.

use serde_json::{Map, Value};

use super::{
    fmt_num, json_text, num, ExplainMode, NodeKind, Plan, PlanFormat, PlanNode, PlanTable, Prop,
};
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};

/// `(schema, table, alias)` from the rewritten query MySQL notes after an EXPLAIN.
pub type Aliases = Vec<(String, String, String)>;

fn bad(e: impl std::fmt::Display) -> DbError {
    DbError::internal(tr!(EXPLAIN_CANT_READ_PLAN_MYSQL_RETURNED, e))
}

// ---------------------------------------------------------------------------------------
// JSON version 1
// ---------------------------------------------------------------------------------------

pub fn parse_v1(text: &str, aliases: &Aliases) -> DbResult<Plan> {
    let value: Value = serde_json::from_str(text.trim()).map_err(bad)?;
    let mut plan = Plan::new(DbKind::Mysql, ExplainMode::Estimate, PlanFormat::MysqlJson);
    plan.raw = serde_json::to_string_pretty(&value).unwrap_or_else(|_| text.to_owned());
    let block = value
        .get("query_block")
        .and_then(Value::as_object)
        .ok_or_else(|| bad(trs!(EXPLAIN_NO_QUERY_BLOCK)))?;
    let mut ctx = V1 {
        aliases,
        plan: &mut plan,
    };
    ctx.query_block(None, block, None);
    if let Some(&r) = plan.roots.first() {
        plan.summary.total_cost = plan.nodes[r].total_cost;
    }
    plan.compute_self();
    plan.summarize_nodes();
    Ok(plan)
}

struct V1<'a> {
    aliases: &'a Aliases,
    plan: &'a mut Plan,
}

/// Subquery lists of a query block / table, with where they sit.
fn subquery_lists() -> [(&'static str, &'static str); 7] {
    [
        ("attached_subqueries", trs!(EXPLAIN_SUBQUERY_CONDITION)),
        ("select_list_subqueries", trs!(EXPLAIN_SUBQUERY_SELECT_LIST)),
        (
            "optimized_away_subqueries",
            trs!(EXPLAIN_OPTIMIZED_AWAY_SUBQUERY),
        ),
        ("having_subqueries", trs!(EXPLAIN_SUBQUERY_HAVING)),
        ("order_by_subqueries", trs!(EXPLAIN_SUBQUERY_ORDER)),
        ("group_by_subqueries", trs!(EXPLAIN_SUBQUERY_GROUP)),
        (
            "update_value_subqueries",
            trs!(EXPLAIN_SUBQUERY_UPDATE_VALUE),
        ),
    ]
}

impl V1<'_> {
    fn query_block(
        &mut self,
        parent: Option<usize>,
        b: &Map<String, Value>,
        role: Option<String>,
    ) -> usize {
        let select_id = num(b.get("select_id")).map(fmt_num).unwrap_or_default();
        let mut node = PlanNode::new(format!("query_block #{select_id}"));
        node.label = tr!(EXPLAIN_QUERY_BLOCK_SELECT_ID, select_id);
        node.kind = NodeKind::Subquery;
        node.role = role;
        node.total_cost = b.get("cost_info").and_then(|c| num(c.get("query_cost")));
        if let Some(m) = b.get("message").and_then(Value::as_str) {
            node.detail = Some(m.to_owned());
        }
        props(&mut node, b, &["select_id", "message"]);
        if let Some(c) = b.get("cost_info") {
            node.prop(
                "query_cost",
                c.get("query_cost").map(json_text).unwrap_or_default(),
            );
        }
        let id = self.plan.push(parent, node);
        self.body(id, b);
        id
    }

    /// The operations inside a query block / operation, in the order they nest.
    fn body(&mut self, id: usize, b: &Map<String, Value>) {
        for key in [
            "ordering_operation",
            "grouping_operation",
            "duplicates_removal",
            "windowing",
            "buffer_result",
        ] {
            if let Some(Value::Object(op)) = b.get(key) {
                let child = self.operation(id, key, op);
                self.body(child, op);
            }
        }
        if let Some(Value::Object(u)) = b.get("union_result") {
            self.union(id, u);
        }
        if let Some(Value::Array(list)) = b.get("nested_loop") {
            self.nested_loop(id, list);
        }
        if let Some(Value::Object(t)) = b.get("table") {
            self.table(id, t, None);
        }
        self.subqueries(id, b);
    }

    fn operation(&mut self, parent: usize, key: &str, op: &Map<String, Value>) -> usize {
        let (label, kind) = match key {
            "ordering_operation" => (trs!(EXPLAIN_SORT_ORDER), NodeKind::Sort),
            "grouping_operation" => (trs!(EXPLAIN_GROUP_GROUP), NodeKind::Aggregate),
            "duplicates_removal" => (trs!(EXPLAIN_DISTINCT_DISTINCT), NodeKind::Aggregate),
            "windowing" => (trs!(EXPLAIN_WINDOW_FUNCTION), NodeKind::Aggregate),
            _ => (trs!(EXPLAIN_BUFFER_RESULT), NodeKind::Materialize),
        };
        let mut node = PlanNode::new(key);
        node.label = label.into();
        node.kind = kind;
        let flag = |k: &str| op.get(k).and_then(Value::as_bool).unwrap_or(false);
        node.filesort = flag("using_filesort");
        node.temp_table = flag("using_temporary_table");
        let mut extra = Vec::new();
        if node.filesort {
            extra.push("Using filesort");
        }
        if node.temp_table {
            extra.push("Using temporary");
        }
        if !extra.is_empty() {
            node.detail = Some(extra.join("; "));
        }
        props(&mut node, op, &[]);
        self.plan.push(Some(parent), node)
    }

    fn union(&mut self, parent: usize, u: &Map<String, Value>) {
        let mut node = PlanNode::new("union_result");
        node.label = trs!(EXPLAIN_UNION).into();
        node.kind = NodeKind::Combine;
        node.temp_table = u
            .get("using_temporary_table")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if node.temp_table {
            node.detail = Some("Using temporary".into());
        }
        props(&mut node, u, &[]);
        let id = self.plan.push(Some(parent), node);
        if let Some(Value::Array(specs)) = u.get("query_specifications") {
            for s in specs {
                if let Some(Value::Object(b)) = s.get("query_block") {
                    self.query_block(Some(id), b, None);
                }
            }
        }
    }

    fn nested_loop(&mut self, parent: usize, list: &[Value]) {
        let tables: Vec<&Map<String, Value>> = list
            .iter()
            .filter_map(|t| t.get("table").and_then(Value::as_object))
            .collect();
        if tables.len() == 1 {
            self.table(parent, tables[0], None);
            return;
        }
        let mut node = PlanNode::new("nested_loop");
        node.label = trs!(EXPLAIN_NESTED_LOOP_JOIN).into();
        node.kind = NodeKind::Join;
        node.total_cost = tables
            .last()
            .and_then(|t| t.get("cost_info"))
            .and_then(|c| num(c.get("prefix_cost")));
        node.est_rows = tables
            .last()
            .and_then(|t| num(t.get("rows_produced_per_join")));
        let id = self.plan.push(Some(parent), node);
        let mut loops = 1.0;
        for t in tables {
            self.table(id, t, Some(loops));
            loops = num(t.get("rows_produced_per_join")).unwrap_or(loops);
        }
    }

    /// A table access. `loops`: rows produced by the tables before it in a nested loop.
    fn table(&mut self, parent: usize, t: &Map<String, Value>, loops: Option<f64>) -> usize {
        let s = |k: &str| t.get(k).and_then(Value::as_str);
        let access = s("access_type").unwrap_or("");
        let covering = t
            .get("using_index")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (label, kind) = access_label(access, covering);
        let mut node = PlanNode::new(if access.is_empty() {
            "table".to_owned()
        } else {
            format!("type={access}")
        });
        node.label = label.to_owned();
        node.kind = kind;
        let name = s("table_name").unwrap_or("");
        let (schema, table) = resolve(self.aliases, name);
        node.relation = Some(table.clone()).filter(|t| !t.is_empty());
        node.schema = schema;
        if table != name {
            node.alias = Some(name.to_owned());
        }
        if name.starts_with('<') {
            // <derived2>, <subquery3>, <union1,2>: materialized results, not tables.
            node.kind = if kind == NodeKind::FullScan {
                NodeKind::OtherScan
            } else {
                kind
            };
            node.label = tr!(EXPLAIN_LABEL_NAME, label, name);
            node.relation = None;
            node.schema = None;
        }
        node.index = s("key").map(str::to_owned);
        let examined = num(t.get("rows_examined_per_scan"));
        let filtered = num(t.get("filtered"));
        node.table_rows = examined;
        node.est_rows = match (examined, filtered) {
            (Some(e), Some(f)) => Some(e * f / 100.0),
            (e, _) => e,
        };
        node.est_loops = loops.filter(|l| *l > 1.0);
        if let Some(c) = t.get("cost_info").and_then(Value::as_object) {
            node.total_cost = match (num(c.get("read_cost")), num(c.get("eval_cost"))) {
                (Some(r), Some(e)) => Some(r + e),
                (r, e) => r.or(e),
            };
        }
        if let Some(cond) = s("attached_condition") {
            node.filter = Some(cond.to_owned());
            if let (Some(e), Some(f)) = (examined, filtered) {
                node.removed_rows = Some(e * (1.0 - f / 100.0) * loops.unwrap_or(1.0));
            }
        }
        if let Some(Value::Array(parts)) = t.get("used_key_parts") {
            node.condition(
                &crate::i18n::msg::EXPLAIN_INDEX_COLUMNS_USED,
                parts.iter().map(json_text).collect::<Vec<_>>().join(", "),
            );
        }
        if let Some(r) = t.get("ref") {
            node.condition(&crate::i18n::msg::EXPLAIN_REF, json_text(r));
        }
        if let Some(r) = s("index_condition") {
            node.condition(&crate::i18n::msg::EXPLAIN_PUSHED_DOWN_INDEX_CONDITION, r);
        }
        if let Some(p) = t.get("possible_keys") {
            node.condition(&crate::i18n::msg::EXPLAIN_POSSIBLE_KEYS, json_text(p));
        } else if kind == NodeKind::FullScan {
            node.condition(&crate::i18n::msg::EXPLAIN_POSSIBLE_KEYS, trs!(EXPLAIN_NONE));
        }
        if let Some(j) = s("using_join_buffer") {
            node.detail = Some(tr!(EXPLAIN_JOIN_BUFFER_J, j));
        }
        if let Some(l) = loops.filter(|l| *l > 1.0) {
            node.condition(&crate::i18n::msg::EXPLAIN_ESTIMATED_LOOPS, fmt_num(l.round()));
        }
        for (k, zh) in [
            ("update", trs!(EXPLAIN_UPDATE)),
            ("delete", trs!(EXPLAIN_DELETE)),
            ("insert", trs!(EXPLAIN_INSERT)),
        ] {
            if t.get(k).and_then(Value::as_bool) == Some(true) {
                node.label = tr!(EXPLAIN_ZH_LABEL, zh, label = node.label);
                node.kind = if node.kind == NodeKind::FullScan {
                    NodeKind::FullScan
                } else {
                    node.kind
                };
            }
        }
        props(&mut node, t, &[]);
        if let Some(c) = t.get("cost_info").and_then(Value::as_object) {
            for (k, v) in c {
                node.prop(k.clone(), json_text(v));
            }
        }
        let id = self.plan.push(Some(parent), node);
        if let Some(Value::Object(m)) = t.get("materialized_from_subquery") {
            if let Some(Value::Object(b)) = m.get("query_block") {
                self.query_block(
                    Some(id),
                    b,
                    Some(trs!(EXPLAIN_MATERIALIZED_SUBQUERY).into()),
                );
            }
        }
        self.subqueries(id, t);
        id
    }

    fn subqueries(&mut self, parent: usize, b: &Map<String, Value>) {
        for (key, role) in subquery_lists() {
            if let Some(Value::Array(list)) = b.get(key) {
                for s in list {
                    if let Some(Value::Object(qb)) = s.get("query_block") {
                        let dependent = s.get("dependent").and_then(Value::as_bool) == Some(true);
                        let role = if dependent {
                            tr!(EXPLAIN_ROLE_CORRELATED_RUNS_ONCE_PER, role)
                        } else {
                            (*role).to_owned()
                        };
                        self.query_block(Some(parent), qb, Some(role));
                    }
                }
            }
        }
    }
}

/// Label and kind of a version-1 `access_type` (also the tabular `type` column).
fn access_label(access: &str, covering: bool) -> (&'static str, NodeKind) {
    let index = if covering {
        NodeKind::IndexOnlyScan
    } else {
        NodeKind::IndexScan
    };
    match access {
        "ALL" => (trs!(EXPLAIN_FULL_TABLE_SCAN), NodeKind::FullScan),
        "index" => (
            if covering {
                trs!(EXPLAIN_FULL_INDEX_SCAN_COVERING_INDEX)
            } else {
                trs!(EXPLAIN_FULL_INDEX_SCAN)
            },
            NodeKind::FullIndexScan,
        ),
        "range" => (trs!(EXPLAIN_INDEX_RANGE_SCAN), index),
        "ref" => (trs!(EXPLAIN_INDEX_SEARCH), index),
        "eq_ref" => (trs!(EXPLAIN_UNIQUE_INDEX_SEARCH), index),
        "ref_or_null" => (trs!(EXPLAIN_INDEX_SEARCH_NULL), index),
        "const" => (trs!(EXPLAIN_CONSTANT_SEARCH), index),
        "system" => (trs!(EXPLAIN_SINGLE_ROW_SYSTEM_TABLE), NodeKind::OtherScan),
        "index_merge" => (trs!(EXPLAIN_INDEX_MERGE), NodeKind::IndexScan),
        "fulltext" => (trs!(EXPLAIN_FULL_TEXT_INDEX), NodeKind::IndexScan),
        "unique_subquery" | "index_subquery" => {
            (trs!(EXPLAIN_SUBQUERY_INDEX_SEARCH), NodeKind::IndexScan)
        }
        "" => (trs!(EXPLAIN_TABLE), NodeKind::Other),
        _ => (trs!(EXPLAIN_READ_TABLE), NodeKind::OtherScan),
    }
}

/// Alias → (schema, table) from the EXPLAIN note.
fn resolve(aliases: &Aliases, name: &str) -> (Option<String>, String) {
    match aliases
        .iter()
        .find(|(_, _, a)| a == name)
        .or_else(|| aliases.iter().find(|(_, t, _)| t == name))
    {
        Some((s, t, _)) => (Some(s.clone()), t.clone()),
        None => (None, name.to_owned()),
    }
}

/// `` `db`.`table` `alias` `` and `` `db`.`table` `` in the rewritten query of an EXPLAIN note.
pub fn aliases_from_note(note: &str) -> Aliases {
    let mut out: Aliases = Vec::new();
    let parts = backticked(note);
    // `a`.`b`: the two are joined by a dot.
    let dotted = |i: usize| {
        i + 1 < parts.len()
            && parts[i].1 + 1 == parts[i + 1].0
            && note.as_bytes().get(parts[i].1) == Some(&b'.')
    };
    let mut i = 0;
    while i < parts.len() {
        if !dotted(i) {
            i += 1;
            continue;
        }
        if dotted(i + 1) {
            // `db`.`alias`.`column`
            i += 3;
            continue;
        }
        let (schema, table) = (parts[i].2.clone(), parts[i + 1].2.clone());
        // `db`.`table` `alias`: only a space between.
        let (alias, used) = match parts.get(i + 2) {
            Some(next) if note[parts[i + 1].1..next.0].trim().is_empty() && !dotted(i + 2) => {
                (next.2.clone(), 3)
            }
            _ => (table.clone(), 2),
        };
        let before = note[..parts[i].0].trim_end().to_ascii_lowercase();
        let is_table = ["from", "join", ",", "update", "into", "("]
            .iter()
            .any(|k| before.ends_with(k));
        if is_table
            && !out
                .iter()
                .any(|(s, t, a)| *s == schema && *t == table && *a == alias)
        {
            out.push((schema, table, alias));
        }
        i += used;
    }
    out
}

/// Backticked names: (start of the opening backtick, end after the closing one, name).
fn backticked(s: &str) -> Vec<(usize, usize, String)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'`' {
            let start = i;
            let mut name = String::new();
            i += 1;
            while i < b.len() {
                if b[i] == b'`' {
                    if b.get(i + 1) == Some(&b'`') {
                        name.push('`');
                        i += 2;
                        continue;
                    }
                    break;
                }
                let ch_len = s[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                name.push_str(&s[i..i + ch_len]);
                i += ch_len;
            }
            out.push((start, i + 1, name));
        } else if b[i] == b'\'' {
            // Skip string literals: they can hold backticks.
            i += 1;
            while i < b.len() && b[i] != b'\'' {
                if b[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
        }
        i += 1;
    }
    out
}

fn props(node: &mut PlanNode, m: &Map<String, Value>, skip: &[&str]) {
    for (k, v) in m {
        if skip.contains(&k.as_str())
            || v.is_object()
            || (v.is_array() && v.as_array().is_some_and(|a| a.iter().any(Value::is_object)))
        {
            continue;
        }
        node.props.push(Prop {
            id: "",
            key: k.clone(),
            value: json_text(v),
        });
    }
}

// ---------------------------------------------------------------------------------------
// JSON version 2 (iterator tree) and TREE text
// ---------------------------------------------------------------------------------------

pub fn parse_v2(text: &str, mode: ExplainMode) -> DbResult<Plan> {
    let value: Value = serde_json::from_str(text.trim()).map_err(bad)?;
    let root = value
        .as_object()
        .ok_or_else(|| bad(trs!(EXPLAIN_NOT_JSON_OBJECT)))?;
    let mut plan = Plan::new(DbKind::Mysql, mode, PlanFormat::MysqlJson2);
    plan.raw = serde_json::to_string_pretty(&value).unwrap_or_else(|_| text.to_owned());
    v2_node(&mut plan, None, root, mode);
    finish_tree(&mut plan);
    Ok(plan)
}

fn v2_node(
    plan: &mut Plan,
    parent: Option<usize>,
    n: &Map<String, Value>,
    mode: ExplainMode,
) -> usize {
    let s = |k: &str| n.get(k).and_then(Value::as_str);
    let op = s("operation").unwrap_or("?");
    let mut node = from_operation(op);
    // Structured fields win over what the text says.
    if let Some(t) = s("table_name") {
        node.relation = Some(t.to_owned());
        node.alias = s("alias").filter(|a| *a != t).map(str::to_owned);
    }
    if let Some(sc) = s("schema_name") {
        node.schema = Some(sc.to_owned());
    }
    if let Some(ix) = s("index_name") {
        node.index = Some(ix.to_owned());
    }
    match s("access_type") {
        Some("index") => {
            let covering = n.get("covering").and_then(Value::as_bool) == Some(true);
            node.kind = match s("index_access_type") {
                Some("index_scan") => NodeKind::FullIndexScan,
                _ if covering => NodeKind::IndexOnlyScan,
                _ => NodeKind::IndexScan,
            };
        }
        Some("table") if node.relation.as_deref().is_some_and(|t| t.starts_with('<')) => {
            node.kind = NodeKind::OtherScan
        }
        Some("sort") => node.filesort = true,
        Some("temp_table_aggregate" | "materialize") => node.temp_table = true,
        _ => {}
    }
    if let Some(c) = s("condition") {
        node.filter = Some(c.to_owned());
    }
    if let Some(c) = s("lookup_condition") {
        node.condition(&crate::i18n::msg::EXPLAIN_COND_LOOKUP, c);
    }
    if let Some(Value::Array(f)) = n.get("sort_fields") {
        node.condition(
            &crate::i18n::msg::EXPLAIN_SORT_KEY,
            f.iter().map(json_text).collect::<Vec<_>>().join(", "),
        );
    }
    if let Some(Value::Array(r)) = n.get("ranges") {
        node.condition(
            &crate::i18n::msg::EXPLAIN_INDEX_RANGE,
            r.iter().map(json_text).collect::<Vec<_>>().join(" OR "),
        );
    }
    node.est_rows = num(n.get("estimated_rows"));
    node.total_cost = num(n.get("estimated_total_cost"));
    if mode == ExplainMode::Analyze {
        node.loops = num(n.get("actual_loops"));
        // null actuals: the iterator never ran (a UNION branch after the LIMIT was reached).
        if node.loops.is_none_or(|l| l == 0.0) {
            node.never_executed = true;
        } else {
            node.act_rows = num(n.get("actual_rows"));
            if let (Some(t), Some(l)) = (num(n.get("actual_last_row_ms")), node.loops) {
                node.time_ms = Some(t * l);
            }
        }
    }
    if n.get("subquery").and_then(Value::as_bool) == Some(true) {
        node.role = Some(
            s("heading")
                .map(str::to_owned)
                .unwrap_or_else(|| trs!(EXPLAIN_SUBQUERY).into()),
        );
    }
    props(
        &mut node,
        n,
        &["inputs", "inputs_from_select_list", "query"],
    );
    let id = plan.push(parent, node);
    // Subqueries of the SELECT list hang off the node that produces the rows.
    for key in ["inputs", "inputs_from_select_list"] {
        if let Some(Value::Array(inputs)) = n.get(key) {
            for c in inputs.iter().filter_map(Value::as_object) {
                v2_node(plan, Some(id), c, mode);
            }
        }
    }
    id
}

pub fn parse_tree(text: &str, mode: ExplainMode) -> DbResult<Plan> {
    let mut plan = Plan::new(DbKind::Mysql, mode, PlanFormat::MysqlTree);
    plan.raw = text.to_owned();
    // (indent, node id)
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("-> ") else {
            // A continuation of the previous operation (long conditions wrap).
            if let Some(&(_, id)) = stack.last() {
                if !trimmed.is_empty() {
                    let n = &mut plan.nodes[id];
                    n.op.push(' ');
                    n.op.push_str(trimmed);
                }
            }
            continue;
        };
        let indent = line.len() - trimmed.len();
        while stack.last().is_some_and(|&(i, _)| i >= indent) {
            stack.pop();
        }
        let (op, stats) = split_stats(rest);
        let mut node = from_operation(op);
        apply_stats(&mut node, &stats, mode);
        let parent = stack.last().map(|&(_, id)| id);
        // Subqueries are introduced by a line of their own: "-> Select #2 (subquery in condition…)".
        let id = plan.push(parent, node);
        stack.push((indent, id));
    }
    if plan.nodes.is_empty() {
        return Err(bad(trs!(EXPLAIN_NO_PLAN_ROWS)));
    }
    // "Select #2 (subquery …)" lines are headings of the node below them.
    for i in 0..plan.nodes.len() {
        if plan.nodes[i].op.starts_with("Select #") && plan.nodes[i].children.len() == 1 {
            let heading = plan.nodes[i].op.clone();
            let child = plan.nodes[i].children[0];
            plan.nodes[child].role = Some(heading);
        }
    }
    finish_tree(&mut plan);
    Ok(plan)
}

/// `Table scan on o  (cost=516 rows=5080) (actual time=0.07..0.52 rows=5000 loops=1)` →
/// operation and the parenthesized statistics groups.
fn split_stats(line: &str) -> (&str, Vec<&str>) {
    let mut op = line.trim_end();
    let mut groups = Vec::new();
    loop {
        let t = op.trim_end();
        if !t.ends_with(')') {
            break;
        }
        // The matching opening parenthesis.
        let bytes = t.as_bytes();
        let mut depth = 0;
        let mut start = None;
        for i in (0..bytes.len()).rev() {
            match bytes[i] {
                b')' => depth += 1,
                b'(' => {
                    depth -= 1;
                    if depth == 0 {
                        start = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(s) = start else { break };
        let inner = &t[s + 1..t.len() - 1];
        if inner.starts_with("cost=")
            || inner.starts_with("actual time=")
            || inner.starts_with("rows=")
            || inner == "never executed"
        {
            groups.push(inner);
            op = &t[..s];
        } else {
            break;
        }
    }
    (op.trim_end(), groups)
}

fn apply_stats(node: &mut PlanNode, groups: &[&str], mode: ExplainMode) {
    for g in groups {
        if *g == "never executed" {
            node.never_executed = true;
            node.loops = Some(0.0);
            continue;
        }
        let actual = g.starts_with("actual time=");
        for part in g.split_whitespace() {
            let Some((k, v)) = part.split_once('=') else {
                continue;
            };
            let last = |v: &str| v.rsplit("..").next().and_then(|x| x.parse::<f64>().ok());
            match (k, actual) {
                ("cost", false) => node.total_cost = last(v),
                ("rows", false) => node.est_rows = v.parse().ok(),
                ("time", true) => node.time_ms = last(v),
                ("rows", true) => node.act_rows = v.parse().ok(),
                ("loops", true) => node.loops = v.parse().ok(),
                _ => {}
            }
        }
        node.prop(if actual { "actual" } else { "estimate" }, g.to_string());
    }
    if mode == ExplainMode::Analyze {
        if let (Some(t), Some(l)) = (node.time_ms, node.loops) {
            node.time_ms = Some(t * l);
        }
    } else {
        node.time_ms = None;
    }
}

/// Label, kind and table / index named in an iterator's operation text.
fn from_operation(op: &str) -> PlanNode {
    let mut node = PlanNode::new(op);
    let on_using = |rest: &str| -> (Option<String>, Option<String>) {
        // "o using PRIMARY (id=…)" / "t using idx over (…)" / "o"
        let (table, tail) = match rest.split_once(" using ") {
            Some((t, tail)) => (t, Some(tail)),
            None => (rest.split(" (").next().unwrap_or(rest), None),
        };
        let index = tail.map(|t| t.split([' ', '(']).next().unwrap_or(t).to_owned());
        (Some(table.trim().to_owned()), index)
    };
    let (label, kind, detail): (&str, NodeKind, Option<String>);
    if let Some(rest) = op.strip_prefix("Table scan on ") {
        let (t, _) = on_using(rest);
        let temp = t.as_deref().is_some_and(|t| t.starts_with('<'));
        (label, kind, detail) = if temp {
            (
                trs!(EXPLAIN_SCAN_TEMPORARY_TABLE),
                NodeKind::OtherScan,
                None,
            )
        } else {
            (trs!(EXPLAIN_FULL_TABLE_SCAN), NodeKind::FullScan, None)
        };
        node.relation = t;
    } else if let Some((prefix, rest)) = [
        (
            "Single-row covering index lookup on ",
            trs!(EXPLAIN_UNIQUE_INDEX_SINGLE_ROW_SEARCH_COVERING),
        ),
        (
            "Single-row index lookup on ",
            trs!(EXPLAIN_UNIQUE_INDEX_SINGLE_ROW_SEARCH),
        ),
        (
            "Covering index lookup on ",
            trs!(EXPLAIN_INDEX_SEARCH_COVERING_INDEX),
        ),
        ("Index lookup on ", trs!(EXPLAIN_INDEX_SEARCH)),
        (
            "Covering index range scan on ",
            trs!(EXPLAIN_INDEX_RANGE_SCAN_COVERING_INDEX),
        ),
        ("Index range scan on ", trs!(EXPLAIN_INDEX_RANGE_SCAN)),
        (
            "Covering index skip scan on ",
            trs!(EXPLAIN_INDEX_SKIP_SCAN_COVERING_INDEX),
        ),
        ("Index skip scan on ", trs!(EXPLAIN_INDEX_SKIP_SCAN)),
        (
            "Covering index scan on ",
            trs!(EXPLAIN_FULL_INDEX_SCAN_COVERING_INDEX),
        ),
        ("Index scan on ", trs!(EXPLAIN_FULL_INDEX_SCAN)),
        (
            "Full-text index search on ",
            trs!(EXPLAIN_FULL_TEXT_INDEX_SEARCH),
        ),
        (
            "Index range scan (Multi-Range Read) on ",
            trs!(EXPLAIN_INDEX_RANGE_SCAN_MRR),
        ),
        (
            "Index lookup (Multi-Range Read) on ",
            trs!(EXPLAIN_INDEX_SEARCH_MRR),
        ),
        ("Constant row from ", trs!(EXPLAIN_CONSTANT_ROW)),
    ]
    .iter()
    .find_map(|(p, zh)| op.strip_prefix(p).map(|r| ((*p, *zh), r)))
    {
        let (t, ix) = on_using(rest);
        node.relation = t;
        node.index = ix;
        label = prefix.1;
        kind = if prefix.0.starts_with("Index scan") || prefix.0.starts_with("Covering index scan")
        {
            NodeKind::FullIndexScan
        } else if prefix.0.starts_with("Covering") || prefix.0.starts_with("Single-row covering") {
            NodeKind::IndexOnlyScan
        } else if prefix.0.starts_with("Constant") {
            NodeKind::OtherScan
        } else {
            NodeKind::IndexScan
        };
        detail = None;
    } else if let Some(c) = op.strip_prefix("Filter: ") {
        (label, kind, detail) = (trs!(EXPLAIN_FILTER), NodeKind::Filter, None);
        node.filter = Some(c.to_owned());
    } else if op.starts_with("Nested loop ") {
        let jt = op
            .trim_start_matches("Nested loop ")
            .trim_end_matches(" join");
        (label, kind, detail) = (
            trs!(EXPLAIN_NESTED_LOOP_JOIN),
            NodeKind::Join,
            Some(join_zh(jt)),
        );
    } else if op.contains("hash join") {
        let jt = op
            .split(" hash join")
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        (label, kind, detail) = (trs!(EXPLAIN_HASH_JOIN), NodeKind::Join, Some(join_zh(&jt)));
        if let Some(cond) = op.split_once(" hash join ").map(|(_, c)| c) {
            node.condition(&crate::i18n::msg::EXPLAIN_COND_HASH, cond.trim_matches(['(', ')']));
        }
    } else if op.starts_with("Sort row IDs") {
        (label, kind, detail) = (trs!(EXPLAIN_SORT_ROW_IDS_FILESORT), NodeKind::Sort, None);
        node.filesort = true;
    } else if let Some(keys) = op.strip_prefix("Sort: ") {
        (label, kind, detail) = (trs!(EXPLAIN_SORT_FILESORT), NodeKind::Sort, None);
        node.filesort = true;
        node.condition(&crate::i18n::msg::EXPLAIN_SORT_KEY, keys);
    } else if op.starts_with("Aggregate using temporary table") {
        (label, kind, detail) = (
            trs!(EXPLAIN_GROUP_AGGREGATE_TEMPORARY_TABLE),
            NodeKind::Aggregate,
            None,
        );
        node.temp_table = true;
    } else if let Some(f) = op.strip_prefix("Group aggregate: ") {
        (label, kind, detail) = (
            trs!(EXPLAIN_GROUP_AGGREGATE),
            NodeKind::Aggregate,
            Some(f.to_owned()),
        );
    } else if let Some(f) = op.strip_prefix("Aggregate: ") {
        (label, kind, detail) = (
            trs!(EXPLAIN_AGGREGATE),
            NodeKind::Aggregate,
            Some(f.to_owned()),
        );
    } else if op.starts_with("Window aggregate") || op.starts_with("Window multi-pass aggregate") {
        (label, kind, detail) = (trs!(EXPLAIN_WINDOW_FUNCTION), NodeKind::Aggregate, None);
    } else if op.starts_with("Limit") {
        (label, kind, detail) = (trs!(EXPLAIN_LIMIT), NodeKind::Limit, None);
    } else if op.starts_with("Remove duplicates") || op.starts_with("Deduplicate") {
        (label, kind, detail) = (trs!(EXPLAIN_DISTINCT), NodeKind::Aggregate, None);
    } else if op.starts_with("Materialize")
        || op.starts_with("Union materialize")
        || op.starts_with("Union all materialize")
    {
        (label, kind, detail) = (
            trs!(EXPLAIN_MATERIALIZE_TEMPORARY_TABLE),
            NodeKind::Materialize,
            None,
        );
        node.temp_table = true;
    } else if op.starts_with("Temporary table") {
        (label, kind, detail) = (trs!(EXPLAIN_TEMPORARY_TABLE), NodeKind::Materialize, None);
        node.temp_table = true;
    } else if op.starts_with("Stream results") {
        (label, kind, detail) = (trs!(EXPLAIN_STREAM), NodeKind::Other, None);
    } else if op == "Append" {
        (label, kind, detail) = (trs!(EXPLAIN_APPEND_UNION_ALL), NodeKind::Combine, None);
    } else if op.starts_with("Select #") {
        (label, kind, detail) = (trs!(EXPLAIN_SUBQUERY), NodeKind::Subquery, None);
    } else if let Some(t) = op.strip_prefix("Insert into ") {
        (label, kind, detail) = (trs!(EXPLAIN_INSERT), NodeKind::Modify, None);
        node.relation = Some(t.trim().to_owned());
    } else if let Some(t) = op.strip_prefix("Update ") {
        (label, kind, detail) = (trs!(EXPLAIN_UPDATE), NodeKind::Modify, None);
        node.relation = Some(t.split(' ').next().unwrap_or(t).to_owned());
    } else if let Some(t) = op.strip_prefix("Delete from ") {
        (label, kind, detail) = (trs!(EXPLAIN_DELETE), NodeKind::Modify, None);
        node.relation = Some(t.split(' ').next().unwrap_or(t).to_owned());
    } else if op.starts_with("Zero rows") {
        (label, kind, detail) = (trs!(EXPLAIN_NO_ROWS), NodeKind::Other, None);
    } else if op.starts_with("Rows fetched before execution") {
        (label, kind, detail) = (
            trs!(EXPLAIN_FETCHED_BEFORE_EXECUTION),
            NodeKind::Other,
            None,
        );
    } else if op.starts_with("Hash") {
        (label, kind, detail) = (trs!(EXPLAIN_BUILD_HASH_TABLE), NodeKind::Hash, None);
    } else if op.starts_with("<not executable") {
        (label, kind, detail) = (trs!(EXPLAIN_CANT_MEASURE_NODE_NODE), NodeKind::Other, None);
    } else {
        (label, kind, detail) = (op.split(':').next().unwrap_or(op), NodeKind::Other, None);
    }
    node.label = label.to_owned();
    node.kind = kind;
    node.detail = detail;
    node
}

fn join_zh(jt: &str) -> String {
    match jt.trim() {
        "inner" => trs!(EXPLAIN_INNER_JOIN),
        "left" => trs!(EXPLAIN_LEFT_JOIN),
        "semijoin" => trs!(EXPLAIN_SEMI_JOIN_EXISTS),
        "antijoin" => trs!(EXPLAIN_ANTI_JOIN_NOT_EXISTS),
        "full outer" | "outer" => trs!(EXPLAIN_OUTER_JOIN),
        other => return other.to_owned(),
    }
    .to_owned()
}

/// Rows a Filter dropped (its input's rows minus its own), self times, summary.
fn finish_tree(plan: &mut Plan) {
    for i in 0..plan.nodes.len() {
        if plan.nodes[i].kind != NodeKind::Filter {
            continue;
        }
        // The first input is the data; the rest are subqueries of the condition.
        let Some(&input) = plan.nodes[i]
            .children
            .iter()
            .find(|&&c| plan.nodes[c].role.is_none())
        else {
            continue;
        };
        let (n, c) = (&plan.nodes[i], &plan.nodes[input]);
        let removed = match (n.total_act_rows(), c.total_act_rows()) {
            (Some(out), Some(inp)) => Some((inp - out).max(0.0)),
            _ => match (n.est_rows, c.est_rows) {
                (Some(out), Some(inp)) if plan.mode == ExplainMode::Estimate => {
                    Some((inp - out).max(0.0))
                }
                _ => None,
            },
        };
        plan.nodes[i].removed_rows = removed;
    }
    if let Some(&r) = plan.roots.first() {
        let root = &plan.nodes[r];
        plan.summary.total_ms = root.time_ms;
        plan.summary.total_cost = root.total_cost;
        plan.summary.rows_out = root.total_act_rows().or(root.est_rows);
    }
    plan.compute_self();
    plan.summarize_nodes();
}

// ---------------------------------------------------------------------------------------
// Tabular EXPLAIN
// ---------------------------------------------------------------------------------------

/// Columns and rows of the classic EXPLAIN (`id, select_type, table, …, Extra`).
pub fn parse_table(
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    aliases: &Aliases,
) -> Plan {
    let mut plan = Plan::new(DbKind::Mysql, ExplainMode::Estimate, PlanFormat::MysqlTable);
    let col = |name: &str| columns.iter().position(|c| c.eq_ignore_ascii_case(name));
    let (c_type, c_table, c_key, c_rows, c_filtered, c_extra, c_possible, c_ref) = (
        col("type"),
        col("table"),
        col("key"),
        col("rows"),
        col("filtered"),
        col("Extra"),
        col("possible_keys"),
        col("ref"),
    );
    let mut raw = columns.join("\t");
    for r in &rows {
        raw.push('\n');
        raw.push_str(
            &r.iter()
                .map(|v| v.clone().unwrap_or_else(|| "NULL".into()))
                .collect::<Vec<_>>()
                .join("\t"),
        );
        let get = |c: Option<usize>| c.and_then(|i| r.get(i).cloned().flatten());
        let access = get(c_type).unwrap_or_default();
        let extra = get(c_extra).unwrap_or_default();
        let covering = extra.contains("Using index") && !extra.contains("Using index condition");
        let (label, kind) = access_label(&access, covering);
        let mut node = PlanNode::new(if access.is_empty() {
            "row".to_owned()
        } else {
            format!("type={access}")
        });
        node.label = label.into();
        node.kind = kind;
        if let Some(t) = get(c_table) {
            let (schema, table) = resolve(aliases, &t);
            if t.starts_with('<') {
                node.kind = if kind == NodeKind::FullScan {
                    NodeKind::OtherScan
                } else {
                    kind
                };
            } else {
                node.relation = Some(table.clone());
                node.schema = schema;
                if table != t {
                    node.alias = Some(t);
                }
            }
        }
        node.index = get(c_key);
        let examined = get(c_rows).and_then(|v| v.parse::<f64>().ok());
        let filtered = get(c_filtered).and_then(|v| v.parse::<f64>().ok());
        node.table_rows = examined;
        node.est_rows = match (examined, filtered) {
            (Some(e), Some(f)) => Some(e * f / 100.0),
            (e, _) => e,
        };
        node.filesort = extra.contains("Using filesort");
        node.temp_table = extra.contains("Using temporary");
        if extra.contains("Using where") {
            node.filter = Some("Using where".into());
            if let (Some(e), Some(f)) = (examined, filtered) {
                node.removed_rows = Some(e * (1.0 - f / 100.0));
            }
        }
        if !extra.is_empty() {
            node.detail = Some(extra.clone());
        }
        if let Some(p) = get(c_possible) {
            node.condition(&crate::i18n::msg::EXPLAIN_POSSIBLE_KEYS, p);
        }
        if let Some(p) = get(c_ref) {
            node.condition(&crate::i18n::msg::EXPLAIN_REF, p);
        }
        for (i, c) in columns.iter().enumerate() {
            node.prop(
                c.clone(),
                r.get(i).cloned().flatten().unwrap_or_else(|| "NULL".into()),
            );
        }
        plan.push(None, node);
    }
    plan.raw = raw;
    plan.table = Some(PlanTable { columns, rows });
    plan.summarize_nodes();
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explain::test_util::*;
    use crate::explain::{issues, IssueKind};

    const NOTE: &str = "/* select#1 */ select `dbclient`.`c`.`city` AS `city`,count(0) AS `n` from `dbclient`.`customers` `c` join `dbclient`.`orders` `o` semi join (`dbclient`.`order_items`) where ((`dbclient`.`o`.`customer_id` = `dbclient`.`c`.`id`) and (`dbclient`.`o`.`total` > 100.00))";

    #[test]
    fn aliases_in_the_note() {
        let a = aliases_from_note(NOTE);
        assert!(
            a.contains(&("dbclient".into(), "customers".into(), "c".into())),
            "{a:?}"
        );
        assert!(
            a.contains(&("dbclient".into(), "orders".into(), "o".into())),
            "{a:?}"
        );
        assert!(
            !a.iter().any(|(_, t, _)| t == "c" || t == "city"),
            "columns are not tables: {a:?}"
        );
        let b = aliases_from_note("/* select#1 */ select `d`.`orders`.`id` AS `id` from `d`.`orders` where (`d`.`orders`.`status` = 'a`b')");
        assert_eq!(
            b,
            vec![("d".to_owned(), "orders".to_owned(), "orders".to_owned())]
        );
    }

    #[test]
    fn json_v1_tree() {
        let aliases = aliases_from_note(NOTE);
        let mut plan = parse_v1(include_str!("fixtures/mysql_v1.json"), &aliases).unwrap();
        issues::detect(&mut plan, None);
        check_tree(&plan);
        let o = plan
            .nodes
            .iter()
            .find(|n| n.alias.as_deref() == Some("o"))
            .unwrap();
        assert_eq!(o.op, "type=ALL");
        assert_eq!(o.label, "全表扫描");
        assert_eq!(o.relation.as_deref(), Some("orders"));
        assert_eq!(o.schema.as_deref(), Some("dbclient"));
        assert!(o.filter.as_deref().unwrap().contains("total"));
        let order = by_op(&plan, "ordering_operation");
        assert!(order[0].filesort);
        assert!(plan.nodes.iter().any(|n| n.temp_table));
        assert!(has_issue(&plan, IssueKind::FullScan));
        assert!(has_issue(&plan, IssueKind::TempTable) || has_issue(&plan, IssueKind::SortSpill));
        let fs = plan
            .issues
            .iter()
            .find(|i| i.kind == IssueKind::FullScan)
            .unwrap();
        let ix = fs.index.as_ref().expect("index suggestion");
        assert_eq!(ix.table, "orders");
        assert_eq!(ix.columns, ["total"]);
        assert!(plan
            .summary
            .full_scans
            .contains(&"dbclient.orders".to_owned()));
    }

    #[test]
    fn json_v1_union_and_subqueries() {
        let mut plan = parse_v1(include_str!("fixtures/mysql_v1_union.json"), &Vec::new()).unwrap();
        issues::detect(&mut plan, None);
        check_tree(&plan);
        assert_eq!(by_op(&plan, "union_result").len(), 1);
        assert!(plan
            .nodes
            .iter()
            .any(|n| n.role.as_deref().is_some_and(|r| r.contains("子查询"))));
        assert!(
            plan.nodes
                .iter()
                .filter(|n| n.kind == NodeKind::FullScan)
                .count()
                >= 2
        );
    }

    #[test]
    fn json_v2_analyze() {
        let mut plan = parse_v2(
            include_str!("fixtures/mysql_v2_analyze.json"),
            ExplainMode::Analyze,
        )
        .unwrap();
        issues::detect(&mut plan, None);
        check_tree(&plan);
        assert_eq!(plan.nodes[0].label, "限制行数");
        let scan = plan
            .nodes
            .iter()
            .find(|n| n.op == "Table scan on o")
            .unwrap();
        assert_eq!(scan.relation.as_deref(), Some("orders"));
        assert_eq!(scan.alias.as_deref(), Some("o"));
        assert_eq!(scan.schema.as_deref(), Some("dbclient"));
        assert_eq!(scan.kind, NodeKind::FullScan);
        assert_eq!(scan.act_rows, Some(5000.0));
        let filter = &plan.nodes[scan.parent.unwrap()];
        assert_eq!(filter.kind, NodeKind::Filter);
        assert_eq!(filter.removed_rows, Some(5000.0 - filter.act_rows.unwrap()));
        let lookups: Vec<&PlanNode> = plan
            .nodes
            .iter()
            .filter(|n| n.kind == NodeKind::IndexScan && n.loops.unwrap_or(0.0) > 1000.0)
            .collect();
        assert!(!lookups.is_empty());
        assert!(plan.summary.total_ms.unwrap() > 0.0);
        assert!(plan.summary.indexes.contains(&"PRIMARY".to_owned()));
        assert!(has_issue(&plan, IssueKind::ManyLoops));
        // Index suggestion from the Filter above the scan.
        let fs = plan
            .issues
            .iter()
            .find(|i| i.kind == IssueKind::FullScan && i.index.is_some());
        assert!(fs.is_some(), "{:?}", plan.issues);
    }

    #[test]
    fn json_v2_subqueries() {
        let mut plan = parse_v2(
            include_str!("fixtures/mysql_v2_subqueries.json"),
            ExplainMode::Analyze,
        )
        .unwrap();
        issues::detect(&mut plan, None);
        check_tree(&plan);
        let sub: Vec<&str> = plan
            .nodes
            .iter()
            .filter_map(|n| n.role.as_deref())
            .collect();
        assert!(
            sub.iter()
                .any(|r| r.starts_with("Select #3 (subquery in condition")),
            "{sub:?}"
        );
        assert!(
            sub.iter()
                .any(|r| r.starts_with("Select #2 (subquery in projection; dependent)")),
            "{sub:?}"
        );
        // The filter's removed rows come from its data input (113 read under the LIMIT, 50
        // kept), not from the subquery.
        let f = plan
            .nodes
            .iter()
            .find(|n| n.op.starts_with("Filter: (o.total"))
            .unwrap();
        assert_eq!(f.removed_rows, Some(63.0));
        let lookup = plan
            .nodes
            .iter()
            .find(|n| n.op.starts_with("Covering index lookup on i"))
            .unwrap();
        assert_eq!(
            (lookup.kind, lookup.loops),
            (NodeKind::IndexOnlyScan, Some(50.0))
        );
        // The UNION branch after the LIMIT was full never ran.
        let berlin = plan
            .nodes
            .iter()
            .find(|n| n.op == "Table scan on customers")
            .unwrap();
        assert!(berlin.never_executed);
        assert!(!plan.summary.full_scans.is_empty());
    }

    #[test]
    fn tree_text() {
        let mut plan = parse_tree(
            include_str!("fixtures/mysql_tree_analyze.txt"),
            ExplainMode::Analyze,
        )
        .unwrap();
        issues::detect(&mut plan, None);
        check_tree(&plan);
        assert_eq!(plan.nodes.len(), 12);
        let scan = plan
            .nodes
            .iter()
            .find(|n| n.op == "Table scan on o")
            .unwrap();
        assert_eq!(scan.relation.as_deref(), Some("o"));
        assert_eq!((scan.act_rows, scan.loops), (Some(5000.0), Some(1.0)));
        assert_eq!(scan.est_rows, Some(5080.0));
        // `533e-6..641e-6 rows=0.53 loops=4685`
        let dedup = plan
            .nodes
            .iter()
            .find(|n| n.op.starts_with("Remove duplicates"))
            .unwrap();
        assert_eq!(dedup.loops, Some(4685.0));
        assert!((dedup.time_ms.unwrap() - 641e-6 * 4685.0).abs() < 1e-6);
        let lookup = plan
            .nodes
            .iter()
            .find(|n| n.op.starts_with("Single-row index lookup on c"))
            .unwrap();
        assert_eq!(lookup.index.as_deref(), Some("PRIMARY"));
        assert_eq!(lookup.relation.as_deref(), Some("c"));
        assert!((plan.summary.total_ms.unwrap() - 5.24).abs() < 1e-9);
        let (op, stats) = split_stats("Filter: (o.total > 100.00)  (cost=516 rows=1693) (actual time=0.03..0.5 rows=4685 loops=1)");
        assert_eq!(op, "Filter: (o.total > 100.00)");
        assert_eq!(stats.len(), 2);
        let (op, stats) =
            split_stats("Index range scan on t using idx over (10 < a)  (never executed)");
        assert_eq!(op, "Index range scan on t using idx over (10 < a)");
        assert_eq!(stats, ["never executed"]);
    }

    #[test]
    fn tabular_fallback() {
        let text = include_str!("fixtures/mysql_table.tsv");
        let mut lines = text.lines();
        let columns: Vec<String> = lines
            .next()
            .unwrap()
            .split('\t')
            .map(str::to_owned)
            .collect();
        let rows: Vec<Vec<Option<String>>> = lines
            .map(|l| {
                l.split('\t')
                    .map(|v| {
                        if v == "NULL" {
                            None
                        } else {
                            Some(v.to_owned())
                        }
                    })
                    .collect()
            })
            .collect();
        let mut plan = parse_table(columns, rows, &Vec::new());
        issues::detect(&mut plan, None);
        assert!(plan.table.is_some());
        assert_eq!(plan.nodes.len(), 2);
        assert_eq!(plan.nodes[0].kind, NodeKind::FullScan);
        assert!(plan.nodes[0].filesort && plan.nodes[0].temp_table);
        assert!(has_issue(&plan, IssueKind::FullScan));
    }
}
