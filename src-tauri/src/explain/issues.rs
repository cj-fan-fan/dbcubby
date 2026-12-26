//! What in a plan is worth a look, in plain words, each with why it matters: full scans of big
//! tables, estimates far from what happened, sorts and hashes that spilled to disk, nested
//! loops that ran a step many times, filters that threw most rows away, MongoDB reading many
//! more documents than it returned. Where an index on some columns may help, the issue carries
//! them (only ever "may help": the planner may still prefer a scan).

use super::predicate;
use super::{
    fmt_num, mongo, ExplainMode, IndexSuggestion, Issue, IssueKind, NodeKind, Plan, PlanFormat,
    PlanNode, Severity,
};
use crate::drivers::DbKind;

/// A full scan of fewer rows than this is not worth mentioning.
pub const SCAN_ROWS: f64 = 1000.0;
/// …and this many makes it serious.
pub const SCAN_ROWS_CRITICAL: f64 = 100_000.0;
/// Estimate and actual differ by this factor (either way)…
pub const MISESTIMATE_RATIO: f64 = 10.0;
/// …on at least this many rows (the bigger side, all loops).
pub const MISESTIMATE_ROWS: f64 = 100.0;
pub const MANY_LOOPS: f64 = 1000.0;
/// A filter dropped at least this many rows, and at least `FILTER_RATIO` times what it kept.
pub const FILTER_ROWS: f64 = 1000.0;
pub const FILTER_RATIO: f64 = 10.0;
/// MongoDB read this many times the documents it returned…
pub const DOCS_RATIO: f64 = 10.0;
/// …and at least this many.
pub const DOCS_MIN: f64 = 500.0;

/// Fills `plan.issues`. `sql`: the statement, for SQLite (whose plans name no condition).
pub fn detect(plan: &mut Plan, sql: Option<&str>) {
    let mut out: Vec<Issue> = Vec::new();
    let order = plan.walk();
    let total_ms = plan
        .summary
        .total_ms
        .or_else(|| plan.roots.first().and_then(|&r| plan.nodes[r].time_ms));
    for &id in &order {
        let n = &plan.nodes[id];
        if n.never_executed {
            continue;
        }
        if n.kind == NodeKind::FullScan {
            full_scan(plan, id, sql, &mut out);
        }
        if plan.kind == DbKind::Mongodb && mongo::lookup_scans(n) {
            lookup_scan(plan, id, &mut out);
        }
        misestimate(plan, id, &mut out);
        spills(plan, id, &mut out);
        many_loops(plan, id, total_ms, &mut out);
        filter_heavy(plan, id, sql, &mut out);
    }
    if plan.kind == DbKind::Mongodb {
        docs_examined(plan, &mut out);
    }
    // One "build an index" button per index.
    let mut seen: Vec<IndexSuggestion> = Vec::new();
    for i in &mut out {
        if let Some(ix) = &i.index {
            if seen.contains(ix) {
                i.index = None;
            } else {
                seen.push(ix.clone());
            }
        }
    }
    // Most severe first, then in plan order.
    let pos = |node: Option<usize>| {
        node.and_then(|n| order.iter().position(|&o| o == n))
            .unwrap_or(usize::MAX)
    };
    out.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then(pos(a.node).cmp(&pos(b.node)))
    });
    plan.issues = out;
}

/// `orders`, or `orders（o）`.
fn table_name(n: &PlanNode) -> String {
    match (&n.relation, &n.alias) {
        (Some(r), Some(a)) if a != r => tr!(EXPLAIN_R, r, a),
        (Some(r), _) => r.clone(),
        _ => n.label.clone(),
    }
}

/// A whole number with thousands separators: 28,767.
pub fn rows(v: f64) -> String {
    let n = v.round();
    if !n.is_finite() || n.abs() >= 1e15 {
        return fmt_num(n);
    }
    let digits = (n.abs() as u64).to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0.0 {
        out.insert(0, '-');
    }
    out
}

/// The condition that filters a scan's rows, and the rows it dropped (all loops): the scan's
/// own, or for MySQL the `Filter` iterator right above it.
fn effective_filter(plan: &Plan, id: usize) -> (Option<String>, Option<f64>, Option<usize>) {
    let n = &plan.nodes[id];
    if n.filter.is_some() {
        return (n.filter.clone(), n.removed_rows, Some(id));
    }
    if let Some(p) = n.parent {
        let p = &plan.nodes[p];
        if p.kind == NodeKind::Filter && p.children.first() == Some(&id) {
            return (p.filter.clone(), p.removed_rows, Some(p.id));
        }
    }
    (None, None, None)
}

/// Rows a scan read: actual (out + filtered away), else the table size or the estimate.
/// `(rows, estimated)`.
fn rows_read(plan: &Plan, id: usize) -> Option<(f64, bool)> {
    let n = &plan.nodes[id];
    if let Some(d) = n.docs_examined {
        return Some((d, false));
    }
    if let Some(out) = n.total_act_rows() {
        let removed = if n.filter.is_some() {
            n.removed_rows.unwrap_or(0.0)
        } else {
            0.0
        };
        return Some((out + removed, false));
    }
    let loops = n.est_loops.unwrap_or(1.0);
    if let Some(t) = n.table_rows {
        return Some((t * loops, true));
    }
    // PostgreSQL estimates count rows that pass the filter; a scan reads the whole table.
    n.est_rows.map(|e| (e * loops, true))
}

/// Columns an index on this scan's table could use, from the plan's condition (or the
/// statement's WHERE for SQLite).
fn suggestion(plan: &Plan, id: usize, sql: Option<&str>) -> Option<IndexSuggestion> {
    let n = &plan.nodes[id];
    if plan.kind == DbKind::Mongodb {
        return mongo::suggest_index(plan, id);
    }
    let table = n.relation.clone()?;
    if table.starts_with('<') {
        return None;
    }
    let mut names: Vec<&str> = vec![table.as_str()];
    if let Some(a) = &n.alias {
        names.push(a);
    }
    let mut cols: Vec<predicate::ColumnUse> = Vec::new();
    let (filter, _, _) = effective_filter(plan, id);
    let mut conds: Vec<String> = filter.into_iter().collect();
    // Conditions an index scan already uses come first: they are columns of the index to extend.
    for c in &n.conditions {
        let index_keys = [
            trs!(EXPLAIN_COND_INDEX),
            trs!(EXPLAIN_COND_JOIN_FILTER),
            trs!(EXPLAIN_COND_HASH),
            trs!(EXPLAIN_COND_LOOKUP),
        ];
        if index_keys.contains(&c.key.as_str()) {
            conds.insert(0, c.value.clone());
        }
    }
    if conds.is_empty() && plan.kind == DbKind::Sqlite {
        if let Some(w) = sql.and_then(|s| predicate::where_clause(s, false)) {
            conds.push(w.to_owned());
        }
    }
    for c in conds {
        // SQLite's own `(a=? AND b>?)` is in the same style.
        for u in predicate::columns(&c, &names, plan.kind == DbKind::Postgres) {
            if !cols.iter().any(|x| x.column == u.column) {
                cols.push(u);
            }
        }
    }
    if cols.is_empty() {
        return None;
    }
    // Equality first, then one range column (more ranges do not help a B-tree).
    let mut columns: Vec<String> = cols
        .iter()
        .filter(|c| c.equality)
        .map(|c| c.column.clone())
        .collect();
    if let Some(r) = cols.iter().find(|c| !c.equality) {
        columns.push(r.column.clone());
    }
    columns.truncate(4);
    Some(IndexSuggestion {
        schema: n.schema.clone(),
        table,
        columns,
        statement: None,
    })
}

fn advice_for(ix: &Option<IndexSuggestion>) -> Option<String> {
    ix.as_ref().map(|ix| match &ix.statement {
        Some(s) => tr!(
            EXPLAIN_INDEX_COLUMNS_TABLE_MAY_HELP,
            table = ix.table,
            columns = ix.columns.join(", "),
            s
        ),
        None => tr!(
            EXPLAIN_INDEX_TABLE_COLUMNS_MAY_HELP,
            table = ix.table,
            columns = ix.columns.join(", ")
        ),
    })
}

fn full_scan(plan: &Plan, id: usize, sql: Option<&str>, out: &mut Vec<Issue>) {
    let n = &plan.nodes[id];
    let read = rows_read(plan, id);
    if read.is_some_and(|(r, _)| r < SCAN_ROWS) {
        return;
    }
    let name = table_name(n);
    let (filter, removed, _) = effective_filter(plan, id);
    let kept = match (n.docs_examined, n.act_rows) {
        (Some(_), Some(r)) => Some(r),
        _ => n.total_act_rows().map(|r| {
            if filter.is_some() && n.filter.is_none() {
                r - removed.unwrap_or(0.0)
            } else {
                r
            }
        }),
    };
    let ix = if filter.is_some() || plan.kind == DbKind::Sqlite || plan.kind == DbKind::Mongodb {
        suggestion(plan, id, sql)
    } else {
        None
    };
    let doc = plan.kind == DbKind::Mongodb;
    let (unit, what) = if doc {
        (trs!(EXPLAIN_DOCUMENTS_WORD), trs!(EXPLAIN_WHOLE_COLLECTION))
    } else {
        (trs!(EXPLAIN_ROWS), trs!(EXPLAIN_WHOLE_TABLE))
    };
    let (title, detail, severity) = match read {
        None => (
            tr!(EXPLAIN_FULL_TABLE_SCAN_NAME, name),
            tr!(EXPLAIN_READS_WHAT_START_END_FINE, what),
            Severity::Info,
        ),
        Some((r, est)) => {
            // Read again on every loop (the inner side of a nested loop, a hash built in each
            // parallel worker). A parallel-aware scan's loops are workers sharing one read.
            let parallel = n.op.starts_with("Parallel ");
            let repeat = n
                .loops
                .filter(|l| *l > 1.0)
                .or(n.est_loops.filter(|l| *l > 1.0))
                .filter(|_| !parallel);
            let once = repeat.map_or(r, |l| r / l);
            // "约 28,767 行" / "30,000 份文档": one read of the table.
            let amount = format!(
                "{}{} {unit}",
                if est { trs!(EXPLAIN_ABOUT) } else { "" },
                rows(once)
            );
            let mut detail = match (filter.is_some() || doc && n.filter.is_some(), kept) {
                (true, Some(k)) if !est => {
                    tr!(
                        EXPLAIN_FIND_MATCHING_UNIT_ALL_AMOUNT_WHAT,
                        matching = rows(k),
                        unit,
                        what,
                        amount
                    )
                }
                (true, _) => tr!(
                    EXPLAIN_FIND_MATCHING_UNIT_ALL_AMOUNT,
                    unit = if doc {
                        trs!(EXPLAIN_DOCUMENTS)
                    } else {
                        trs!(EXPLAIN_ROWS)
                    },
                    what,
                    amount
                ),
                (false, _) => tr!(EXPLAIN_READ_AMOUNT_WHAT_NORMAL_IF, what, amount),
            };
            if let Some(l) = repeat {
                detail.push_str(&tr!(
                    EXPLAIN_INSIDE_LOOP_WHOLE_TABLE_WAS,
                    loops = rows(l),
                    rows = rows(r),
                    unit
                ));
            }
            if doc {
                if let (Some(d), Some(out_rows)) =
                    (plan.summary.docs_examined, plan.summary.rows_out)
                {
                    if d >= DOCS_RATIO * out_rows.max(1.0) {
                        detail.push_str(&tr!(
                            EXPLAIN_WHOLE_QUERY_EXAMINED_RETURNED_ONLY,
                            examined = rows(d),
                            out_rows = rows(out_rows)
                        ));
                    }
                }
            }
            let title = match repeat {
                Some(l) => tr!(
                    EXPLAIN_FULL_TABLE_SCAN_NAME_AMOUNT_LOOPS,
                    name,
                    amount,
                    loops = rows(l)
                ),
                None => tr!(EXPLAIN_FULL_TABLE_SCAN_NAME_AMOUNT, name, amount),
            };
            (
                title,
                detail,
                if r >= SCAN_ROWS_CRITICAL {
                    Severity::Critical
                } else {
                    Severity::Warning
                },
            )
        }
    };
    let advice = advice_for(&ix).or_else(|| {
        (filter.is_none() && !doc).then(|| trs!(EXPLAIN_WITHOUT_FILTER_FULL_TABLE_SCAN).to_owned())
    });
    out.push(Issue {
        kind: IssueKind::FullScan,
        severity,
        node: Some(id),
        title,
        detail,
        advice,
        advice_has_index: ix.is_some(),
        index: ix,
    });
}

fn lookup_scan(plan: &Plan, id: usize, out: &mut Vec<Issue>) {
    let n = &plan.nodes[id];
    let coll = n
        .relation
        .clone()
        .unwrap_or_else(|| trs!(EXPLAIN_ANOTHER_COLLECTION).into());
    let field = n
        .conditions
        .iter()
        .find(|c| c.id == crate::i18n::msg::EXPLAIN_FOREIGN_FIELD.key)
        .map(|c| c.value.clone())
        .unwrap_or_default();
    let ix = mongo::suggest_index(plan, id);
    out.push(Issue {
        kind: IssueKind::FullScan,
        severity: Severity::Warning,
        node: Some(id),
        title: tr!(EXPLAIN_LOOKUP_SCANS_COLL_FULLY, coll),
        detail: tr!(EXPLAIN_WHEN_EACH_DOCUMENT_LOOKS_MATCHES, coll, field),
        advice: advice_for(&ix),
        advice_has_index: ix.is_some(),
        index: ix,
    });
}

fn misestimate(plan: &Plan, id: usize, out: &mut Vec<Issue>) {
    let n = &plan.nodes[id];
    if plan.mode != ExplainMode::Analyze {
        return;
    }
    let (Some(est), Some(act)) = (n.est_rows, n.act_rows) else {
        return;
    };
    let loops = n.loops.unwrap_or(1.0);
    if loops == 0.0 {
        return;
    }
    let (hi, lo) = if est > act { (est, act) } else { (act, est) };
    let ratio = hi / lo.max(1.0);
    if ratio < MISESTIMATE_RATIO || hi * loops < MISESTIMATE_ROWS {
        return;
    }
    // Under a LIMIT, scans stop early: fewer actual rows than estimated is expected there.
    if act < est && has_limit_above(plan, id) {
        return;
    }
    // A table to run ANALYZE on: this node's, or the first one below it.
    let table = n.relation.clone().or_else(|| first_table(plan, id));
    let cmd = match (plan.kind, &table) {
        (DbKind::Postgres, Some(t)) => format!("ANALYZE {t};"),
        (DbKind::Mysql, Some(t)) => format!("ANALYZE TABLE {t};"),
        (DbKind::Sqlite, Some(t)) => format!("ANALYZE {t};"),
        (DbKind::Postgres, None) => "ANALYZE;".into(),
        _ => "ANALYZE".into(),
    };
    let dir = if act > est {
        trs!(EXPLAIN_MORE)
    } else {
        trs!(EXPLAIN_FEWER)
    };
    out.push(Issue {
        kind: IssueKind::Misestimate,
        severity: if ratio >= 1000.0 {
            Severity::Warning
        } else {
            Severity::Info
        },
        node: Some(id),
        title: tr!(
            EXPLAIN_LABEL_ESTIMATED_EST_ACTUALLY_ACT,
            label = n.label,
            est = rows(est),
            act = rows(act),
            dir,
            ratio = fmt_num((ratio * 10.0).round() / 10.0)
        ),
        detail: trs!(EXPLAIN_DATABASE_PICKS_JOIN_METHODS_ORDER).into(),
        advice: Some(tr!(EXPLAIN_UPDATE_STATISTICS_LOOK_AGAIN_CMD, cmd)),
        advice_has_index: false,
        index: None,
    });
}

fn has_limit_above(plan: &Plan, id: usize) -> bool {
    let mut p = plan.nodes[id].parent;
    while let Some(i) = p {
        if plan.nodes[i].kind == NodeKind::Limit {
            return true;
        }
        p = plan.nodes[i].parent;
    }
    false
}

fn first_table(plan: &Plan, id: usize) -> Option<String> {
    let mut stack = vec![id];
    while let Some(i) = stack.pop() {
        if let Some(r) = &plan.nodes[i].relation {
            if !r.starts_with('<') {
                return Some(r.clone());
            }
        }
        stack.extend(plan.nodes[i].children.iter().rev());
    }
    None
}

fn spills(plan: &Plan, id: usize, out: &mut Vec<Issue>) {
    let n = &plan.nodes[id];
    if let Some(how) = &n.spill {
        let sort = n.kind == NodeKind::Sort;
        let (what, advice) = match plan.kind {
            DbKind::Postgres => (
                if sort {
                    trs!(EXPLAIN_SORT)
                } else {
                    trs!(EXPLAIN_GROUPING_HASH)
                },
                trs!(EXPLAIN_RAISE_WORK_MEM_E_G),
            ),
            DbKind::Mongodb => (
                if sort {
                    trs!(EXPLAIN_SORT)
                } else {
                    trs!(EXPLAIN_STEP)
                },
                trs!(EXPLAIN_REDUCE_DOCUMENTS_INVOLVED_LET_INDEX),
            ),
            _ => (trs!(EXPLAIN_STEP), trs!(EXPLAIN_REDUCE_ROWS_INVOLVED)),
        };
        let is_batches = n.batches.is_some_and(|b| b > 1.0);
        if !is_batches {
            out.push(Issue {
                kind: IssueKind::SortSpill,
                severity: Severity::Warning,
                node: Some(id),
                title: tr!(EXPLAIN_WHAT_DIDNT_FIT_MEMORY_SPILLED, what),
                detail: tr!(EXPLAIN_LABEL_HOW_DISK_MUCH_SLOWER, label = n.label, how),
                advice: Some(advice.into()),
                advice_has_index: false,
                index: None,
            });
        }
    }
    if let Some(b) = n.batches.filter(|b| *b > 1.0) {
        out.push(Issue {
            kind: IssueKind::HashBatches,
            severity: Severity::Warning,
            node: Some(id),
            title: tr!(EXPLAIN_HASH_TABLE_WAS_SPLIT_INTO, batches = rows(b)),
            detail: trs!(EXPLAIN_HASH_TABLE_DIDNT_FIT_MEMORY).into(),
            advice: Some(trs!(EXPLAIN_RAISE_WORK_MEM_HASH_MEM).into()),
            advice_has_index: false,
            index: None,
        });
    }
    if n.filesort {
        out.push(Issue {
            kind: IssueKind::SortSpill,
            severity: Severity::Info,
            node: Some(id),
            title: trs!(EXPLAIN_EXTRA_SORT_NEEDED_USING_FILESORT).into(),
            detail: trs!(EXPLAIN_ROWS_ARENT_READ_NEEDED_ORDER).into(),
            advice: Some(trs!(EXPLAIN_IF_INDEX_CAN_READ_ORDER).into()),
            advice_has_index: false,
            index: None,
        });
    }
    if n.temp_table {
        let (title, detail) = if plan.kind == DbKind::Sqlite {
            (
                trs!(EXPLAIN_USES_TEMPORARY_B_TREE),
                trs!(EXPLAIN_SQLITE_BUILT_TEMPORARY_B_TREE),
            )
        } else {
            (
                trs!(EXPLAIN_USES_TEMPORARY_TABLE_USING_TEMPORARY),
                trs!(EXPLAIN_INTERMEDIATE_RESULTS_GROUPING_DISTINCT_UNION),
            )
        };
        out.push(Issue {
            kind: IssueKind::TempTable,
            severity: Severity::Info,
            node: Some(id),
            title: title.into(),
            detail: detail.into(),
            advice: Some(trs!(EXPLAIN_IF_INDEX_CAN_READ_GROUPING).into()),
            advice_has_index: false,
            index: None,
        });
    }
}

fn many_loops(plan: &Plan, id: usize, total_ms: Option<f64>, out: &mut Vec<Issue>) {
    let n = &plan.nodes[id];
    if n.workers_planned.is_some() {
        return; // parallel workers, not a loop
    }
    let (loops, est) = match (n.loops, n.est_loops) {
        (Some(l), _) if plan.mode == ExplainMode::Analyze => (l, false),
        (_, Some(l)) => (l, true),
        _ => return,
    };
    if loops < MANY_LOOPS {
        return;
    }
    // Report the top of a looping subtree only.
    if let Some(p) = n.parent {
        let p = &plan.nodes[p];
        if p.loops.or(p.est_loops).unwrap_or(1.0) >= MANY_LOOPS {
            return;
        }
    }
    let share = match (n.time_ms, total_ms) {
        (Some(t), Some(all)) if all > 0.0 => Some(t / all),
        _ => None,
    };
    let scan = n.kind == NodeKind::FullScan;
    let severity = if scan || share.is_some_and(|s| s >= 0.3) {
        Severity::Warning
    } else {
        Severity::Info
    };
    let about = if est { trs!(EXPLAIN_ESTIMATED) } else { "" };
    let mut detail = trs!(EXPLAIN_NESTED_LOOP_STEP_RUNS_ONCE).to_owned();
    if let (Some(t), Some(s)) = (n.time_ms, share) {
        detail.push_str(&tr!(
            EXPLAIN_THESE_LOOPS_TOOK_MS_TOTAL,
            ms = fmt_num((t * 100.0).round() / 100.0),
            pct = format!("{:.0}", s * 100.0)
        ));
    }
    let ix = if scan || n.kind == NodeKind::Filter {
        suggestion(plan, id, None)
    } else {
        None
    };
    out.push(Issue {
        kind: IssueKind::ManyLoops,
        severity,
        node: Some(id),
        title: tr!(
            EXPLAIN_LABEL_RAN_LOOPS_ABOUT,
            label = n.label,
            about,
            loops = rows(loops)
        ),
        detail,
        advice: advice_for(&ix)
            .or_else(|| Some(trs!(EXPLAIN_CHECK_WHETHER_JOIN_CONDITION_COLUMNS).into())),
        advice_has_index: ix.is_some(),
        index: ix,
    });
}

fn filter_heavy(plan: &Plan, id: usize, sql: Option<&str>, out: &mut Vec<Issue>) {
    let n = &plan.nodes[id];
    let Some(removed) = n.removed_rows else {
        return;
    };
    if n.filter.is_none() {
        return;
    }
    // Full scans say it already.
    if n.kind == NodeKind::FullScan
        || n.children.first().is_some_and(|&c| {
            n.kind == NodeKind::Filter && plan.nodes[c].kind == NodeKind::FullScan
        })
    {
        return;
    }
    let kept = n
        .total_act_rows()
        .or_else(|| n.est_rows.map(|e| e * n.est_loops.unwrap_or(1.0)))
        .unwrap_or(0.0);
    if removed < FILTER_ROWS || removed < FILTER_RATIO * kept.max(1.0) {
        return;
    }
    let scan_id = if n.kind == NodeKind::Filter {
        n.children.first().copied().unwrap_or(id)
    } else {
        id
    };
    let ix = if plan.nodes[scan_id].kind.is_scan() {
        suggestion(plan, scan_id, sql)
    } else {
        None
    };
    out.push(Issue {
        kind: IssueKind::FilterHeavy,
        severity: if removed >= SCAN_ROWS_CRITICAL {
            Severity::Warning
        } else {
            Severity::Info
        },
        node: Some(id),
        title: tr!(
            EXPLAIN_FILTERED_OUT_REMOVED_KEEPING_ONLY,
            removed = rows(removed),
            kept = rows(kept)
        ),
        detail: tr!(EXPLAIN_LABEL_READ_ROWS_FIRST_THEN, label = n.label),
        advice: advice_for(&ix).or_else(|| Some(trs!(EXPLAIN_IF_CONDITION_COLUMNS_CAN_GO).into())),
        advice_has_index: ix.is_some(),
        index: ix,
    });
}

/// MongoDB: far more documents read than returned. Per node (a `FETCH` / `COLLSCAN` whose filter
/// dropped most), and for a find as a whole (sort + limit over many matches); not after
/// `$group` / `$count`, which make few documents out of many on purpose.
fn docs_examined(plan: &Plan, out: &mut Vec<Issue>) {
    let reduces = plan.nodes.iter().any(|n| n.kind == NodeKind::Aggregate);
    let mut worst: Option<(usize, f64, f64)> = None;
    for n in &plan.nodes {
        let Some(d) = n.docs_examined else { continue };
        let returned = if reduces {
            n.act_rows
        } else {
            plan.summary.rows_out.or(n.act_rows)
        };
        let Some(r) = returned else { continue };
        if d >= DOCS_MIN && d >= DOCS_RATIO * r.max(1.0) && worst.is_none_or(|(_, wd, _)| d > wd) {
            worst = Some((n.id, d, r));
        }
    }
    let Some((id, d, r)) = worst else { return };
    if out
        .iter()
        .any(|i| i.node == Some(id) && i.kind == IssueKind::FullScan)
    {
        return;
    }
    let ix = mongo::suggest_index(plan, id);
    out.push(Issue {
        kind: IssueKind::DocsExamined,
        severity: Severity::Warning,
        node: Some(id),
        title: tr!(
            EXPLAIN_EXAMINED_RETURNED_ONLY_RETURNED,
            examined = rows(d),
            returned = rows(r)
        ),
        detail: trs!(EXPLAIN_INDEX_USED_ISNT_SELECTIVE_ENOUGH).into(),
        advice: advice_for(&ix)
            .or_else(|| Some(trs!(EXPLAIN_MAKE_INDEX_INCLUDE_MORE_CONDITION).into())),
        advice_has_index: ix.is_some(),
        index: ix,
    });
}

impl Plan {
    /// Whether this format has per-node actual numbers.
    pub fn has_actuals(&self) -> bool {
        self.mode == ExplainMode::Analyze
            && !matches!(
                self.format,
                PlanFormat::MysqlJson | PlanFormat::MysqlTable | PlanFormat::SqliteQueryPlan
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explain::Plan;

    fn plan(mode: ExplainMode) -> Plan {
        Plan::new(DbKind::Postgres, mode, PlanFormat::PgJson)
    }

    fn scan(rel: &str) -> PlanNode {
        let mut n = PlanNode::new("Seq Scan");
        n.label = "全表扫描".into();
        n.kind = NodeKind::FullScan;
        n.relation = Some(rel.into());
        n
    }

    #[test]
    fn small_scans_are_fine() {
        let mut p = plan(ExplainMode::Analyze);
        let mut n = scan("t");
        (n.act_rows, n.loops) = (Some(500.0), Some(1.0));
        p.push(None, n);
        detect(&mut p, None);
        assert!(p.issues.is_empty(), "{:?}", p.issues);
    }

    #[test]
    fn repeated_scans_count_one_read_and_the_loops() {
        // A hash built in each of 2 parallel workers reads the 20,000-row table twice.
        let mut p = plan(ExplainMode::Analyze);
        let mut n = scan("customers");
        (n.act_rows, n.loops) = (Some(1000.0), Some(2.0));
        n.filter = Some("(city = 'Paris'::text)".into());
        n.removed_rows = Some(38_000.0);
        p.push(None, n);
        // A parallel-aware scan: its 2 loops are workers sharing one read of the table.
        let mut par = scan("orders");
        par.op = "Parallel Seq Scan".into();
        (par.act_rows, par.loops) = (Some(3000.0), Some(2.0));
        par.filter = Some("(status = 'refunded'::text)".into());
        par.removed_rows = Some(294_000.0);
        p.push(None, par);
        detect(&mut p, None);
        let titles: Vec<_> = p
            .issues
            .iter()
            .filter(|i| i.kind == IssueKind::FullScan)
            .map(|i| (i.title.as_str(), i.detail.as_str()))
            .collect();
        assert_eq!(titles[0].0, "全表扫描 orders（300,000 行）");
        assert!(!titles[0].1.contains("循环"), "{}", titles[0].1);
        assert_eq!(titles[1].0, "全表扫描 customers（20,000 行 × 2 次）");
        assert!(
            titles[1].1.contains("整张表的 20,000 行都读了一遍"),
            "{}",
            titles[1].1
        );
        assert!(
            titles[1].1.contains("被读了 2 次，合计 40,000 行"),
            "{}",
            titles[1].1
        );
    }

    #[test]
    fn big_filtered_scan_suggests_an_index() {
        let mut p = plan(ExplainMode::Analyze);
        let mut n = scan("orders");
        (n.act_rows, n.loops, n.est_rows) = (Some(30.0), Some(1.0), Some(25.0));
        n.filter = Some("((status)::text = 'new'::text)".into());
        n.removed_rows = Some(199_970.0);
        p.push(None, n);
        detect(&mut p, None);
        assert_eq!(p.issues.len(), 1, "{:?}", p.issues);
        let i = &p.issues[0];
        assert_eq!(
            (i.kind, i.severity),
            (IssueKind::FullScan, Severity::Critical)
        );
        assert_eq!(i.title, "全表扫描 orders（200,000 行）");
        assert_eq!(i.index.as_ref().unwrap().columns, ["status"]);
        assert!(i.advice.as_ref().unwrap().contains("可能有帮助"));
    }

    #[test]
    fn unfiltered_scan_has_no_index_hint() {
        let mut p = plan(ExplainMode::Estimate);
        let mut n = scan("events");
        n.est_rows = Some(50_000.0);
        p.push(None, n);
        detect(&mut p, None);
        let i = &p.issues[0];
        assert!(i.index.is_none());
        assert!(i.title.contains("约"));
        assert!(i.advice.as_ref().unwrap().contains("没有过滤条件"));
    }

    #[test]
    fn misestimates_both_ways() {
        let mut p = plan(ExplainMode::Analyze);
        let mut j = PlanNode::new("Hash Join");
        j.label = "哈希连接".into();
        j.kind = NodeKind::Join;
        (j.est_rows, j.act_rows, j.loops) = (Some(10.0), Some(40_000.0), Some(1.0));
        let root = p.push(None, j);
        let mut s = scan("items");
        (s.est_rows, s.act_rows, s.loops) = (Some(900.0), Some(880.0), Some(1.0));
        p.push(Some(root), s);
        detect(&mut p, None);
        let m: Vec<&Issue> = p
            .issues
            .iter()
            .filter(|i| i.kind == IssueKind::Misestimate)
            .collect();
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].node, Some(0));
        assert!(m[0].advice.as_ref().unwrap().contains("ANALYZE items;"));
        assert!(m[0].title.contains("多"));
        // Estimates are not judged without ANALYZE.
        let mut e = plan(ExplainMode::Estimate);
        let mut j = PlanNode::new("Hash Join");
        j.label = "x".into();
        (j.est_rows, j.act_rows) = (Some(10.0), Some(40_000.0));
        e.push(None, j);
        detect(&mut e, None);
        assert!(e.issues.is_empty());
    }

    #[test]
    fn fewer_rows_under_limit_is_expected() {
        let mut p = plan(ExplainMode::Analyze);
        let mut l = PlanNode::new("Limit");
        (l.label, l.kind) = ("限制行数".into(), NodeKind::Limit);
        let root = p.push(None, l);
        let mut s = PlanNode::new("Index Scan");
        (s.label, s.kind) = ("索引扫描".into(), NodeKind::IndexScan);
        (s.est_rows, s.act_rows, s.loops) = (Some(100_000.0), Some(10.0), Some(1.0));
        p.push(Some(root), s);
        detect(&mut p, None);
        assert!(!p.issues.iter().any(|i| i.kind == IssueKind::Misestimate));
    }

    #[test]
    fn loops_and_heavy_filters() {
        let mut p = plan(ExplainMode::Analyze);
        let mut nl = PlanNode::new("Nested Loop");
        (nl.label, nl.kind) = ("嵌套循环连接".into(), NodeKind::Join);
        (nl.time_ms, nl.loops, nl.act_rows) = (Some(100.0), Some(1.0), Some(5000.0));
        let root = p.push(None, nl);
        let mut outer = PlanNode::new("Index Scan");
        (outer.label, outer.kind, outer.relation) =
            ("索引扫描".into(), NodeKind::IndexScan, Some("a".into()));
        (outer.act_rows, outer.loops, outer.time_ms) = (Some(5.0), Some(1.0), Some(1.0));
        outer.filter = Some("(flag = true)".into());
        outer.removed_rows = Some(20_000.0);
        p.push(Some(root), outer);
        let mut inner = PlanNode::new("Index Scan");
        (inner.label, inner.kind, inner.relation) =
            ("索引扫描".into(), NodeKind::IndexScan, Some("b".into()));
        (inner.act_rows, inner.loops, inner.time_ms) = (Some(1.0), Some(5000.0), Some(80.0));
        let i = p.push(Some(root), inner);
        let mut leaf = PlanNode::new("Result");
        leaf.label = "x".into();
        (leaf.loops, leaf.act_rows) = (Some(5000.0), Some(1.0));
        p.push(Some(i), leaf);
        p.summary.total_ms = Some(100.0);
        detect(&mut p, None);
        let loops: Vec<&Issue> = p
            .issues
            .iter()
            .filter(|i| i.kind == IssueKind::ManyLoops)
            .collect();
        assert_eq!(loops.len(), 1, "only the top of the loop: {:?}", p.issues);
        assert_eq!(loops[0].severity, Severity::Warning); // 80% of the time
        let f = p
            .issues
            .iter()
            .find(|i| i.kind == IssueKind::FilterHeavy)
            .unwrap();
        assert_eq!(f.index.as_ref().unwrap().columns, ["flag"]);
    }

    #[test]
    fn spills_batches_and_temp() {
        let mut p = plan(ExplainMode::Analyze);
        let mut s = PlanNode::new("Sort");
        (s.label, s.kind) = ("排序".into(), NodeKind::Sort);
        s.spill = Some("external merge，磁盘 3,200 kB".into());
        let r = p.push(None, s);
        let mut h = PlanNode::new("Hash");
        (h.label, h.kind) = ("建哈希表".into(), NodeKind::Hash);
        h.batches = Some(8.0);
        h.spill = Some("8 批".into());
        p.push(Some(r), h);
        detect(&mut p, None);
        assert_eq!(
            p.issues
                .iter()
                .filter(|i| i.kind == IssueKind::SortSpill)
                .count(),
            1
        );
        assert_eq!(
            p.issues
                .iter()
                .filter(|i| i.kind == IssueKind::HashBatches)
                .count(),
            1
        );
        assert!(p.issues[0].advice.as_ref().unwrap().contains("work_mem"));
    }

    #[test]
    fn same_index_once() {
        let mut p = plan(ExplainMode::Analyze);
        let mut a = scan("orders");
        (a.act_rows, a.loops) = (Some(10.0), Some(2000.0));
        a.filter = Some("(customer_id = 7)".into());
        a.removed_rows = Some(4_000_000.0);
        p.push(None, a);
        detect(&mut p, None);
        let with_index = p.issues.iter().filter(|i| i.index.is_some()).count();
        assert_eq!(with_index, 1, "{:?}", p.issues);
        assert!(p.issues.iter().any(|i| i.kind == IssueKind::ManyLoops));
        assert!(
            p.issues
                .iter()
                .any(|i| i.kind == IssueKind::FullScan && i.detail.contains("被读了 2,000 次")),
            "{:?}",
            p.issues
        );
        assert_eq!(
            (rows(1234567.4), rows(999.0), rows(-1000.0)),
            ("1,234,567".into(), "999".into(), "-1,000".into())
        );
    }
}
