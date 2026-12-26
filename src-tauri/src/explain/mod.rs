//! Execution plans: getting them (EXPLAIN, EXPLAIN ANALYZE, MongoDB `explain`), reading each
//! database's format into one tree ([`Plan`]), and pointing at what looks slow ([`issues`]).
//!
//! - `pg.rs`: PostgreSQL `EXPLAIN (FORMAT JSON …)`, with CTEs, InitPlan / SubPlan, parallel
//!   workers, Append and partitions.
//! - `mysql.rs`: MySQL `EXPLAIN FORMAT=JSON` (version 1, the estimate), `EXPLAIN ANALYZE
//!   FORMAT=JSON` (version 2, MySQL 8.3+), `EXPLAIN ANALYZE` TREE text (8.0.18–8.2) and the
//!   tabular `EXPLAIN` of old servers (shown as a table, no tree).
//! - `sqlite.rs`: `EXPLAIN QUERY PLAN` rows (id / parent) into a tree.
//! - `mongo.rs`: `explain` of find / aggregate: classic stages, slot-based (SBE) plans matched to
//!   their query plan by `planNodeId`, and aggregation pipelines with `$lookup`.
//! - `issues.rs`: full scans, misestimates, spills, hash batches, loops, filters; index hints.
//! - `predicate.rs`: columns compared in a condition, table aliases (index suggestions).
//! - `statement.rs`: whether a statement writes, and the EXPLAIN text for each database.
//! - `run.rs`: getting a plan on a connection: transactions and rollback, savepoints in the
//!   user's transaction, timeouts and stopping, MyISAM refusal, index checks.
//!
//! Parsing never needs a connection, so every format has unit tests on saved plans
//! (`fixtures/`).

pub mod issues;
pub mod mongo;
pub mod mysql;
pub mod pg;
pub mod predicate;
pub mod run;
pub mod sqlite;
pub mod statement;

use serde::{Deserialize, Serialize};

use crate::drivers::DbKind;

/// Estimate only (`EXPLAIN`), or run the statement and measure (`EXPLAIN ANALYZE`,
/// `executionStats`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExplainMode {
    #[default]
    Estimate,
    Analyze,
}

impl ExplainMode {
    /// The word written to the history and shown on badges.
    pub fn tag(self) -> &'static str {
        match self {
            ExplainMode::Estimate => "EXPLAIN",
            ExplainMode::Analyze => "ANALYZE",
        }
    }
}

/// Where the plan came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PlanFormat {
    PgJson,
    /// `EXPLAIN FORMAT=JSON`, version 1 (query blocks, nested loops, `access_type`).
    MysqlJson,
    /// `explain_json_format_version = 2` (the iterator tree, like TREE).
    MysqlJson2,
    MysqlTree,
    /// Only the tabular `EXPLAIN` was available: shown as a table.
    MysqlTable,
    SqliteQueryPlan,
    Mongo,
}

/// What a node does, for icons, colors and the problem finder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum NodeKind {
    /// Reads every row of a table / collection.
    FullScan,
    /// Walks a whole index (MySQL `type=index`, SQLite `SCAN … USING INDEX`).
    FullIndexScan,
    /// Index range or lookup.
    IndexScan,
    /// Answered from the index alone.
    IndexOnlyScan,
    /// Other ways of reading rows (function, VALUES, CTE scan, temporary table…).
    OtherScan,
    Join,
    Sort,
    Aggregate,
    Hash,
    Materialize,
    Limit,
    Filter,
    /// Gather / Append / UNION / Mongo `$cursor`: puts inputs together.
    Combine,
    Subquery,
    /// INSERT / UPDATE / DELETE.
    Modify,
    #[default]
    Other,
}

impl NodeKind {
    pub fn is_scan(self) -> bool {
        matches!(
            self,
            NodeKind::FullScan
                | NodeKind::FullIndexScan
                | NodeKind::IndexScan
                | NodeKind::IndexOnlyScan
        )
    }
}

/// Shared buffers (PostgreSQL), all loops, children included.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Buffers {
    pub shared_hit: f64,
    pub shared_read: f64,
    pub shared_dirtied: f64,
    pub shared_written: f64,
    pub local_hit: f64,
    pub local_read: f64,
    pub temp_read: f64,
    pub temp_written: f64,
}

impl Buffers {
    pub fn is_empty(&self) -> bool {
        *self == Buffers::default()
    }
}

/// One original property of a node, for the details panel (`key` as the database names it).
/// In `conditions`, `key` is the label in the language of the moment and `id` says which
/// condition it is (the label's message name, never translated): code matches on `id`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Prop {
    #[serde(skip_serializing_if = "str::is_empty")]
    pub id: &'static str,
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanNode {
    pub id: usize,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub depth: u32,
    /// The database's own name: `Seq Scan`, `Table scan on o`, `COLLSCAN`, `SCAN`.
    pub op: String,
    /// Plain Chinese: 全表扫描.
    pub label: String,
    pub kind: NodeKind,
    /// Short extra words after the label (join type, strategy, `Partial`…).
    pub detail: Option<String>,
    /// How the node hangs under its parent when that matters: `CTE x`, `InitPlan 1`,
    /// `SubPlan 2`, `子查询 #2`.
    pub role: Option<String>,
    /// Table / collection read or written.
    pub relation: Option<String>,
    pub schema: Option<String>,
    pub alias: Option<String>,
    pub index: Option<String>,
    /// Rows per loop the planner expected.
    pub est_rows: Option<f64>,
    /// Rows per loop that came out (average over loops).
    pub act_rows: Option<f64>,
    pub loops: Option<f64>,
    /// Estimate only: how many times the planner expects the node to run (MySQL version 1:
    /// rows produced by the tables before it in a nested loop).
    pub est_loops: Option<f64>,
    pub startup_cost: Option<f64>,
    pub total_cost: Option<f64>,
    /// Cost of this node alone (total minus its inputs').
    pub self_cost: Option<f64>,
    /// Time including inputs, all loops (wall clock for parallel nodes), ms.
    pub time_ms: Option<f64>,
    /// Time of this node alone, ms.
    pub self_ms: Option<f64>,
    pub buffers: Option<Buffers>,
    /// Condition that drops rows after reading them.
    pub filter: Option<String>,
    /// Rows the filter dropped, all loops.
    pub removed_rows: Option<f64>,
    /// Other conditions and keys, labeled in Chinese: 索引条件, 连接条件, 排序键…
    pub conditions: Vec<Prop>,
    /// Rows in the table, when known (SQLite: counted; MySQL: rows examined per scan).
    pub table_rows: Option<f64>,
    pub docs_examined: Option<f64>,
    pub keys_examined: Option<f64>,
    pub workers_planned: Option<f64>,
    pub workers_launched: Option<f64>,
    /// ANALYZE: the node never ran (`never executed`, pruned partitions).
    pub never_executed: bool,
    /// The sort (or grouping) wrote to disk: how, in words (`external merge，磁盘 3,200 kB`).
    pub spill: Option<String>,
    /// Hash tables split into this many batches (more than 1 = did not fit in memory).
    pub batches: Option<f64>,
    /// MySQL `Using filesort`.
    pub filesort: bool,
    /// MySQL `Using temporary`, SQLite `USE TEMP B-TREE`.
    pub temp_table: bool,
    pub props: Vec<Prop>,
}

impl PlanNode {
    pub fn new(op: impl Into<String>) -> Self {
        Self {
            op: op.into(),
            ..Default::default()
        }
    }

    /// Rows out of this node over all loops.
    pub fn total_act_rows(&self) -> Option<f64> {
        self.act_rows.map(|r| r * self.loops.unwrap_or(1.0))
    }

    pub fn prop(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.props.push(Prop {
            id: "",
            key: key.into(),
            value: value.into(),
        });
    }

    /// A condition labeled by `label` (worded now, matched later by its name).
    pub fn condition(&mut self, label: &'static crate::i18n::Msg, value: impl Into<String>) {
        let value = value.into();
        if !value.is_empty() {
            self.conditions.push(Prop {
                id: label.key,
                key: crate::i18n::text(label).into(),
                value,
            });
        }
    }

    /// The value of the condition labeled by `label`, whatever the language.
    pub fn condition_value(&self, label: &crate::i18n::Msg) -> Option<&str> {
        self.conditions
            .iter()
            .find(|c| c.id == label.key)
            .map(|c| c.value.as_str())
    }

    /// `schema.table`, or the table.
    pub fn qualified(&self) -> Option<String> {
        let r = self.relation.as_deref()?;
        Some(match self.schema.as_deref() {
            Some(s) if !s.is_empty() => format!("{s}.{r}"),
            _ => r.to_owned(),
        })
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanSummary {
    /// Whole statement: execution time (PostgreSQL), the root's time (MySQL), Mongo's
    /// `executionTimeMillis`.
    pub total_ms: Option<f64>,
    pub planning_ms: Option<f64>,
    pub total_cost: Option<f64>,
    /// Rows (documents) read from tables: actual with ANALYZE, else the estimate.
    pub rows_read: Option<f64>,
    pub rows_read_estimated: bool,
    /// Rows the statement returned (or changed).
    pub rows_out: Option<f64>,
    pub docs_examined: Option<f64>,
    pub keys_examined: Option<f64>,
    /// Indexes used anywhere in the plan.
    pub indexes: Vec<String>,
    /// Tables read whole.
    pub full_scans: Vec<String>,
    /// PostgreSQL triggers: name and time.
    pub triggers: Vec<Prop>,
    /// Non-default settings that change plans (PostgreSQL `SETTINGS`).
    pub settings: Vec<Prop>,
    pub jit: Option<String>,
}

/// The tabular `EXPLAIN` of old MySQL servers, and SQLite's bytecode: columns and rows.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanTable {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum IssueKind {
    FullScan,
    Misestimate,
    SortSpill,
    TempTable,
    HashBatches,
    ManyLoops,
    FilterHeavy,
    DocsExamined,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

/// "An index on these columns may help": opens the designer's index tab with them filled in
/// (MongoDB: a `createIndex` statement to look at, never run).
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IndexSuggestion {
    pub schema: Option<String>,
    pub table: String,
    pub columns: Vec<String>,
    /// MongoDB: `db.<collection>.createIndex({…})`.
    pub statement: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    pub kind: IssueKind,
    pub severity: Severity,
    pub node: Option<usize>,
    pub title: String,
    /// Why it is worth a look, in plain words.
    pub detail: String,
    /// What to try.
    pub advice: Option<String>,
    /// `advice` already says an index may help (it was worded from `index`). Checked instead
    /// of looking for the words, which depend on the language.
    #[serde(skip)]
    pub advice_has_index: bool,
    pub index: Option<IndexSuggestion>,
}

/// What actually ran (ANALYZE): rolled back or not, inside whose transaction.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Executed {
    /// The statement can change data (INSERT / UPDATE / DELETE / MERGE / data-modifying CTE…).
    pub writes: bool,
    /// The work was undone: a transaction of our own was rolled back, or the user's
    /// transaction was rolled back to a savepoint.
    pub rolled_back: bool,
    /// It ran inside the transaction the user had open in the tab (behind a savepoint).
    pub in_user_tx: bool,
    /// Rows the statement changed before the rollback, when the database said.
    pub affected: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub kind: DbKind,
    pub mode: ExplainMode,
    pub format: PlanFormat,
    /// Flat; `children` / `parent` are indexes into it. Roots have no parent.
    pub nodes: Vec<PlanNode>,
    pub roots: Vec<usize>,
    pub summary: PlanSummary,
    pub issues: Vec<Issue>,
    /// Old MySQL: the tabular EXPLAIN, when there is no tree.
    pub table: Option<PlanTable>,
    /// What the database returned, pretty-printed (JSON) or as is (text).
    pub raw: String,
    /// SQLite: the bytecode program (`EXPLAIN`).
    pub bytecode: Option<PlanTable>,
    /// Things worth knowing about how the plan was taken.
    pub notes: Vec<String>,
    /// The user's statement.
    pub statement: String,
    /// What was sent to the server.
    pub explain_sql: String,
    pub executed: Option<Executed>,
    /// ANALYZE was stopped (by the user or the time limit) and the database still answered
    /// (MySQL): the numbers cover only what ran before.
    pub stopped: bool,
    pub server_version: String,
    /// Elapsed on the client, request to answer, ms.
    pub elapsed_ms: f64,
}

impl Plan {
    pub fn new(kind: DbKind, mode: ExplainMode, format: PlanFormat) -> Self {
        Self {
            kind,
            mode,
            format,
            nodes: Vec::new(),
            roots: Vec::new(),
            summary: PlanSummary::default(),
            issues: Vec::new(),
            table: None,
            raw: String::new(),
            bytecode: None,
            notes: Vec::new(),
            statement: String::new(),
            explain_sql: String::new(),
            executed: None,
            stopped: false,
            server_version: String::new(),
            elapsed_ms: 0.0,
        }
    }

    /// Adds `node` under `parent` (a root when `None`); returns its id.
    pub fn push(&mut self, parent: Option<usize>, mut node: PlanNode) -> usize {
        let id = self.nodes.len();
        node.id = id;
        node.parent = parent;
        node.depth = parent.map(|p| self.nodes[p].depth + 1).unwrap_or(0);
        node.children.clear();
        self.nodes.push(node);
        match parent {
            Some(p) => self.nodes[p].children.push(id),
            None => self.roots.push(id),
        }
        id
    }

    /// Self time and self cost of every node (inclusive minus inputs). InitPlans (and CTEs)
    /// are not subtracted from their parent: PostgreSQL does not count them in it.
    pub fn compute_self(&mut self) {
        for i in 0..self.nodes.len() {
            let n = &self.nodes[i];
            let counted = |c: &PlanNode| {
                c.role
                    .as_deref()
                    .is_none_or(|r| !r.starts_with("InitPlan") && !r.starts_with("CTE "))
            };
            let (mut child_ms, mut child_cost) = (0.0, 0.0);
            let (mut any_ms, mut any_cost) = (false, false);
            for &c in &n.children {
                let c = &self.nodes[c];
                if !counted(c) {
                    continue;
                }
                if let Some(t) = c.time_ms {
                    child_ms += t;
                    any_ms = true;
                }
                if let Some(t) = c.total_cost {
                    child_cost += t;
                    any_cost = true;
                }
            }
            let self_ms = n
                .time_ms
                .map(|t| if any_ms { (t - child_ms).max(0.0) } else { t });
            let self_cost = n.total_cost.map(|t| {
                if any_cost {
                    (t - child_cost).max(0.0)
                } else {
                    t
                }
            });
            self.nodes[i].self_ms = self_ms;
            self.nodes[i].self_cost = self_cost;
        }
    }

    /// Summary fields every format fills the same way: indexes, full scans, rows read.
    pub fn summarize_nodes(&mut self) {
        let mut indexes: Vec<String> = Vec::new();
        let mut full: Vec<String> = Vec::new();
        let mut read = 0.0;
        let mut any_read = false;
        let mut estimated = false;
        for n in &self.nodes {
            if let Some(ix) = &n.index {
                if !indexes.contains(ix) {
                    indexes.push(ix.clone());
                }
            }
            if n.kind == NodeKind::FullScan {
                if let Some(t) = n.qualified() {
                    if !full.contains(&t) {
                        full.push(t);
                    }
                }
            }
            // A bitmap index scan only finds row positions; the bitmap heap scan above it reads
            // those rows, so counting both would read every row twice.
            if n.kind.is_scan() && !n.never_executed && n.op != "Bitmap Index Scan" {
                if let Some(rows) = n.total_act_rows() {
                    read += rows + n.removed_rows.unwrap_or(0.0);
                    any_read = true;
                } else if let Some(d) = n.docs_examined {
                    read += d;
                    any_read = true;
                } else if let Some(e) = n.est_rows.or(n.table_rows) {
                    read += e * n.loops.unwrap_or(1.0);
                    any_read = true;
                    estimated = true;
                }
            }
        }
        self.summary.indexes = indexes;
        self.summary.full_scans = full;
        if self.summary.rows_read.is_none() && any_read {
            self.summary.rows_read = Some(read);
            self.summary.rows_read_estimated = estimated;
        }
        if self.summary.total_cost.is_none() {
            self.summary.total_cost = self.roots.first().and_then(|&r| self.nodes[r].total_cost);
        }
    }

    /// Ids in display order (depth first).
    pub fn walk(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.nodes.len());
        let mut stack: Vec<usize> = self.roots.iter().rev().copied().collect();
        while let Some(id) = stack.pop() {
            out.push(id);
            stack.extend(self.nodes[id].children.iter().rev());
        }
        out
    }
}

/// A number for the details panel: integers without decimals, others with up to 3.
pub fn fmt_num(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        let s = format!("{v:.3}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// A JSON value as one line of text for the details panel.
pub fn json_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.as_f64().map(fmt_num).unwrap_or_else(|| n.to_string()),
        serde_json::Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        serde_json::Value::Null => "null".into(),
        serde_json::Value::Array(a) if a.iter().all(|x| x.is_string() || x.is_number()) => {
            a.iter().map(json_text).collect::<Vec<_>>().join(", ")
        }
        other => other.to_string(),
    }
}

/// A JSON number (or a numeric string, MySQL writes `"33.33"`).
pub fn num(v: Option<&serde_json::Value>) -> Option<f64> {
    match v? {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod test_util {
    use super::*;

    pub fn by_op<'a>(plan: &'a Plan, op: &str) -> Vec<&'a PlanNode> {
        plan.nodes.iter().filter(|n| n.op == op).collect()
    }

    pub fn has_issue(plan: &Plan, kind: IssueKind) -> bool {
        plan.issues.iter().any(|i| i.kind == kind)
    }

    /// Parent / child links agree and depths follow them.
    pub fn check_tree(plan: &Plan) {
        for n in &plan.nodes {
            for &c in &n.children {
                assert_eq!(plan.nodes[c].parent, Some(n.id), "child {c} of {}", n.id);
                assert_eq!(plan.nodes[c].depth, n.depth + 1);
            }
            match n.parent {
                Some(p) => assert!(plan.nodes[p].children.contains(&n.id)),
                None => assert!(plan.roots.contains(&n.id)),
            }
            assert!(!n.label.is_empty(), "node {} ({}) has no label", n.id, n.op);
        }
        assert_eq!(plan.walk().len(), plan.nodes.len());
    }
}
