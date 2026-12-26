// Plans for the AI helpers (1.9.0): the estimate shown before an AI statement runs, and the plan
// 为什么慢 sends. Both go through the tab's own session; nothing is executed except EXPLAIN
// ANALYZE, which is offered only on non-production connections, after a confirmation.
import { explainTimeoutMs } from "@/components/tabs/ExplainButton";
import { api, toDbError } from "@/lib/api";
import type { Plan } from "@/lib/explain";
import { notSingle } from "@/lib/aiPlan";
import type { Dialect } from "@/lib/sql";
import type { DbError } from "@/lib/types";
import { tabSeen, useTabs } from "@/stores/tabs";
import { tr } from "@/i18n";

export interface Estimate {
  cost: number | null;
  rows: number | null;
  error?: DbError;
}

/** EXPLAIN (no ANALYZE) of `sql` in the tab's session: estimated cost and rows. */
export async function estimate(tabId: string, sql: string, dialect: Dialect): Promise<Estimate> {
  const why = notSingle(sql, dialect);
  if (why) return { cost: null, rows: null, error: { kind: "query", message: why } };
  const tabs = useTabs.getState();
  const tab = tabs.tabs.find((t) => t.id === tabId);
  if (tab?.kind !== "query") return { cost: null, rows: null };
  // Not beside a statement, a save or Commit: the estimate would wait for it.
  if (tab.running || tab.saving || tab.txBusy) return { cost: null, rows: null, error: { kind: "query", message: tr("ai.tabBusyNoEstimate") } };
  try {
    const out = await tabs.txSession(tabId, (sid) =>
      api.explain(sid, tabSeen(tab), sql, "estimate", { timeoutMs: explainTimeoutMs(), allowProdWrite: false, database: tab.database }),
    );
    tabs.patchTab(tabId, { tx: out.tx });
    return { cost: out.plan.summary.totalCost, rows: out.plan.summary.rowsOut };
  } catch (e) {
    return { cost: null, rows: null, error: toDbError(e) };
  }
}

/**
 * The plan of `statement` the usual way (shown in the tab's 执行计划 view too), as text for
 * the AI: the summary first, then the database's own plan output.
 */
export async function planText(
  tabId: string,
  statement: { sql: string; from: number },
  analyze: boolean,
  dialect: Dialect,
): Promise<{ text: string; plan: Plan } | { error: DbError }> {
  const why = notSingle(statement.sql, dialect);
  if (why) return { error: { kind: "query", message: why, hint: tr("ai.putCursorOneStatementsSelect") } };
  const before = useTabs.getState().tabs.find((t) => t.id === tabId);
  if (before?.kind !== "query") return { error: { kind: "unsupported", message: tr("ai.onlySQLQueryTabsShow") } };
  const prevKey = before.explain?.current?.key;
  const { explainQuery } = await import("@/components/explain/run");
  await explainQuery(tabId, analyze ? "analyze" : "estimate", [statement]);
  const tab = useTabs.getState().tabs.find((t) => t.id === tabId);
  if (tab?.kind !== "query") return { error: { kind: "internal", message: tr("tabs.tabWasClosed") } };
  const ex = tab.explain;
  if (!ex?.current || ex.current.key === prevKey) {
    return { error: ex?.error ?? { kind: "query", message: tr("ai.noPlanWasObtainedConfirmation") } };
  }
  const p = ex.current.plan;
  const s = p.summary;
  const lines = [
    tr("ai.mode", { modeText: p.mode === "analyze" ? tr("ai.explainANALYZEActuallyRunMeasured") : tr("ai.explainEstimateNotRun") }),
    s.totalCost !== null ? tr("ai.totalCost", { totalCost: s.totalCost }) : "",
    s.rowsOut !== null ? tr("ai.rowsReturned", { rowsOut: s.rowsOut }) : "",
    s.totalMs !== null ? tr("ai.totalTimeMs", { totalMs: s.totalMs }) : "",
    s.indexes.length ? tr("ai.indexesUsed", { indexes: s.indexes.join(tr("common.listSep")) }) : tr("ai.indexesUsedNone"),
    s.fullScans.length ? tr("ai.fullTableScans", { fullScans: s.fullScans.join(tr("common.listSep")) }) : "",
    p.issues.length ? tr("ai.issues", { issues: p.issues.map((i) => `${i.title}${i.detail ? tr("ai.detailInParens", { detail: i.detail }) : ""}`).join(tr("common.semiSep")) }) : "",
    tr("ai.rawPlan"),
    p.raw.slice(0, 20_000),
  ].filter(Boolean);
  return { text: lines.join("\n"), plan: p };
}
