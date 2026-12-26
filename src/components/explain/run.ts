// Taking execution plans in query tabs: the confirmations on production connections, the tab's
// own session (and its open transaction), stop and the time limit, and the plan's state on the
// tab. Also what the plan views do outside themselves: the sidebar, the designer, files.
// Loaded the first time a plan is asked for.
import { writeText } from "@/lib/clipboard";

import { explainTimeoutMs } from "@/components/tabs/ExplainButton";
import { confirmAction } from "@/components/ui/confirm";
import { api, toDbError } from "@/lib/api";
import { tabActions } from "@/lib/commands";
import { isDesignable } from "@/lib/designable";
import { EMPTY_EXPLAIN, type ExplainMode, type ExplainState, type IndexSuggestion, type Plan, planFileName } from "@/lib/explain";
import { notifyHistory } from "@/lib/historyBus";
import type { ConnectionConfig, DbKind, TableRef } from "@/lib/types";
import { uid } from "@/lib/utils";
import { saveDialog } from "@/lib/saveDialog";
import { nodeKey, useConnections } from "@/stores/connections";
import { type MongoTab, type QueryTab, type RunStatement, runTyped, useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import { tr } from "@/i18n";

type PlanTab = QueryTab | MongoTab;
type Statement = { text: string; from: number };

function find(id: string): PlanTab | undefined {
  const t = useTabs.getState().tabs.find((x) => x.id === id);
  return t?.kind === "query" || t?.kind === "mongo" ? t : undefined;
}

/** A statement, a save or Commit / Rollback is under way in the tab (or it was closed): no plan
 *  starts beside it, as the toolbar's button is disabled then. The menu, the shortcut and the AI
 *  come here too. */
function busy(t: PlanTab | undefined): boolean {
  return !t || t.running || (t.kind === "query" && (t.saving || t.txBusy));
}

export function patchExplain(id: string, p: Partial<ExplainState>, extra: Partial<QueryTab> = {}) {
  const t = find(id);
  if (!t) return;
  useTabs.getState().patchTab(id, { ...extra, explain: { ...(t.explain ?? EMPTY_EXPLAIN), ...p } });
}

/** The one statement to explain, or an error shown in the plan view. */
function single(id: string, statements: Statement[] | undefined): Statement | null {
  let error: ExplainState["error"] = null;
  if (!statements || statements.length === 0) {
    error = { kind: "query", message: tr("explain.noStatementExplain"), hint: tr("explain.putCursorStatementTryAgain") };
  } else if (statements.length > 1) {
    error = {
      kind: "query",
      message: tr("explain.plansCoverOneStatementTime", { statementsCount: statements.length }),
      hint: tr("explain.selectOnlyOneWantClear"),
    };
  }
  if (error) {
    patchExplain(id, { error }, { showPlan: true });
    return null;
  }
  return statements![0];
}

function confirmAnalyze(statement: string, mongo: boolean): Promise<boolean> {
  return confirmAction({
    title: tr("explain.actuallyRunProductionConnection"),
    message: mongo
      ? tr("explain.actuallyRunningReallyExecutesQuery")
      : tr("explain.actuallyRunningReallyExecutesStateme"),
    detail: statement,
    confirmLabel: tr("explain.run"),
    tone: "prod",
  });
}

function confirmProdWrite(cfg: ConnectionConfig, statement: string): Promise<boolean> {
  return confirmAction({
    title: tr("explain.confirmAgainRunWriteStatement"),
    message:
      tr("explain.statementChangesDataReallyRuns"),
    detail: statement,
    confirmLabel: tr("explain.runRollBack"),
    tone: "prod",
    typeToConfirm: cfg.name,
    typeLabel: tr("users.typeConnectionName"),
  });
}

/** Runs `get` with the tab marked busy (the toolbar's Stop cancels it) and keeps the result. */
async function take(
  id: string,
  mode: ExplainMode,
  st: Statement,
  get: (allowProdWrite: boolean) => Promise<Plan>,
  cfg: ConnectionConfig | undefined,
) {
  patchExplain(id, { running: mode, error: null }, { running: true, cancelling: false, showPlan: true });
  let allow = false;
  try {
    for (;;) {
      try {
        const plan = await get(allow);
        const cur = find(id);
        if (!cur) return;
        const was = cur.explain ?? EMPTY_EXPLAIN;
        patchExplain(
          id,
          {
            current: { key: uid(), plan, at: Date.now(), database: cur.database },
            running: null,
            error: null,
            selected: null,
            view: was.view === "compare" && !was.pinned ? "tree" : was.view,
          },
          { running: false, cancelling: false, showPlan: true },
        );
        return;
      } catch (e) {
        const err = toDbError(e);
        if (err.code === "EXPLAIN_PROD_WRITE" && !allow && cfg) {
          // Nothing runs while the second confirmation is open.
          patchExplain(id, { running: null }, { running: false, cancelling: false });
          if (await confirmProdWrite(cfg, st.text)) {
            // Something else may have started while the question was open.
            if (busy(find(id))) return;
            allow = true;
            patchExplain(id, { running: mode }, { running: true, cancelling: false });
            continue;
          }
          return;
        }
        const cancelled = !!find(id)?.cancelling || err.code === "CANCELLED" || err.code === "BACKUP_NOT_RUN";
        const docOffset = err.position && st.from >= 0 ? st.from + err.position - 1 : undefined;
        patchExplain(id, { running: null, error: { ...err, docOffset, cancelled } }, { running: false, cancelling: false });
        return;
      }
    }
  } finally {
    notifyHistory();
  }
}

/** Plan of the SQL statement at the cursor (or the selection) of a query tab. */
export async function explainQuery(id: string, mode: ExplainMode, statements: RunStatement[] | undefined) {
  const tab = find(id);
  if (tab?.kind !== "query" || busy(tab)) return;
  const st = single(id, statements?.map((s) => ({ text: s.sql, from: s.from })));
  if (!st) return;
  const cfg = useConnections.getState().getConfig(tab.connId);
  if (mode === "analyze" && cfg?.environment === "prod" && !(await confirmAnalyze(st.text, false))) return;
  // Something else may have started while the question was open.
  if (busy(find(id))) return;
  const tabs = useTabs.getState();
  await take(
    id,
    mode,
    st,
    async (allowProdWrite) => {
      const asProd = { prod: cfg?.environment === "prod", confirmProd: async () => mode !== "analyze" || confirmAnalyze(st.text, false) };
      const out = await runTyped(id, st.text, asProd, (from) => tabs.txSession(id, (sid) =>
        api.explain(sid, from, st.text, mode, { timeoutMs: explainTimeoutMs(), allowProdWrite, database: tab.database }),
      ));
      tabs.patchTab(id, { tx: out.tx });
      return out.plan;
    },
    cfg,
  );
}

/** Plan of the MongoDB find / aggregate at the cursor of a query tab. */
export async function explainMongo(id: string, mode: ExplainMode, statements: Statement[] | undefined) {
  const tab = find(id);
  if (tab?.kind !== "mongo" || tab.running) return;
  const st = single(id, statements);
  if (!st) return;
  const conns = useConnections.getState();
  const cfg = conns.getConfig(tab.connId);
  if (mode === "analyze" && cfg?.environment === "prod" && !(await confirmAnalyze(st.text, true))) return;
  const database = tab.database ?? conns.defaultDatabase(tab.connId) ?? "test";
  await take(
    id,
    mode,
    st,
    () =>
      runTyped(id, st.text, { prod: cfg?.environment === "prod", confirmProd: async () => mode !== "analyze" || confirmAnalyze(st.text, true) }, (from) =>
        useTabs.getState().session(id, (sid) => api.mongoExplain(sid, from, database, st.text, mode, explainTimeoutMs())),
      ),
    cfg,
  );
}

/** The same statement as the plan shown, again (after adding an index, to compare). */
export async function refetch(id: string, mode: ExplainMode) {
  const tab = find(id);
  const statement = tab?.explain?.current?.plan.statement;
  if (!tab || !statement) return;
  // Where it is in the editor now, for error positions (-1: edited since).
  const from = (tab.kind === "query" ? tab.sql : tab.text).indexOf(statement);
  if (tab.kind === "query") await explainQuery(id, mode, [{ sql: statement, from }]);
  else await explainMongo(id, mode, [{ text: statement, from }]);
}

// ---------------------------------------------------------------------------------------
// Tables and indexes named in a plan
// ---------------------------------------------------------------------------------------

/** The sidebar's address of a table a plan names (`schema` is the database on MySQL / MongoDB). */
export function tableRef(tab: PlanTab, kind: DbKind, name: string, schema: string | null): TableRef | null {
  const conns = useConnections.getState();
  const database = tab.database ?? conns.defaultDatabase(tab.connId);
  switch (kind) {
    case "mysql":
    case "mongodb": {
      const db = schema ?? database;
      return db ? { database: db, schema: null, name } : null;
    }
    case "postgres":
      return database ? { database, schema: schema ?? "public", name } : null;
    case "sqlite":
      return { database: database ?? "main", schema: null, name };
    default:
      return null;
  }
}

/** Shows the table in the sidebar: opens the levels above it, selects it and scrolls to it. */
export async function revealTable(tabId: string, kind: DbKind, name: string, schema: string | null) {
  const tab = find(tabId);
  if (!tab) return;
  const ref = tableRef(tab, kind, name, schema);
  if (!ref) return;
  const ui = useUi.getState();
  if (ui.sidebarCollapsed) ui.setSidebarCollapsed(false);
  const c = useConnections.getState();
  if (c.filter) c.setFilter("");
  if (!c.expanded[nodeKey.conn(tab.connId)]) await c.expandConnection(tab.connId);
  if (!useConnections.getState().expanded[nodeKey.db(tab.connId, ref.database)]) await c.expandDatabase(tab.connId, ref.database);
  if (ref.schema && !useConnections.getState().expanded[nodeKey.schema(tab.connId, ref.database, ref.schema)]) {
    await c.expandSchema(tab.connId, ref.database, ref.schema);
  }
  const key = nodeKey.table(tab.connId, ref);
  useConnections.getState().setSelected(key);
  // The row renders on the next frame.
  for (let i = 0; i < 10; i++) {
    await new Promise((r) => requestAnimationFrame(r));
    const row = document.querySelector(`[data-key="${CSS.escape(key)}"]`);
    if (row) {
      row.scrollIntoView({ block: "center" });
      return;
    }
  }
}

export function canDesign(tab: PlanTab): boolean {
  const c = useConnections.getState();
  return isDesignable(c.getConfig(tab.connId)?.kind) && c.status[tab.connId]?.state === "connected";
}

/**
 * Opens the table's designer on its 索引 section: with an index on the suggested columns added
 * to the draft (nothing runs until it is saved), or with the index `focus` selected.
 */
export async function openIndexDesigner(
  tabId: string,
  kind: DbKind,
  table: { name: string; schema: string | null },
  p: { columns?: string[]; focus?: string },
) {
  const tab = find(tabId);
  if (!tab || !canDesign(tab)) return;
  const ref = tableRef(tab, kind, table.name, table.schema);
  if (!ref) return;
  const tabs = useTabs.getState();
  tabs.openDesign(tab.connId, ref);
  const designId = useTabs.getState().activeId;
  if (!designId) return;
  const { proposeIndex } = await import("@/stores/design");
  proposeIndex(designId, p);
}

/** "去建索引": the designer on SQL databases; MongoDB gets the createIndex statement in the editor. */
export function suggestIndex(tabId: string, kind: DbKind, s: IndexSuggestion) {
  if (s.statement) {
    insertBelow(tabId, s.statement);
    return;
  }
  void openIndexDesigner(tabId, kind, { name: s.table, schema: s.schema }, { columns: s.columns });
}

/** Puts a statement into the tab's editor (selected, not run). */
function insertBelow(tabId: string, text: string) {
  tabActions(tabId)?.insert?.(text);
}

// ---------------------------------------------------------------------------------------
// Copy / save
// ---------------------------------------------------------------------------------------

export async function copyText(text: string) {
  await writeText(text).catch(() => navigator.clipboard?.writeText(text));
}

/** Saves the database's own output; returns the path, or null when cancelled. */
export async function savePlan(plan: Plan, at: number): Promise<string | null> {
  const name = planFileName(plan, at);
  const json = name.endsWith(".json");
  const path = await saveDialog({
    title: tr("explain.savePlan"),
    defaultPath: name,
    filters: json ? [{ name: "JSON", extensions: ["json"] }] : [{ name: tr("library.textKind"), extensions: ["txt"] }],
  });
  if (!path) return null;
  await api.explainSave(path, plan.raw);
  return path;
}
