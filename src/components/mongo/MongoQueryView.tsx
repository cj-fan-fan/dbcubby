import { AlertTriangle, ChevronDown, CircleStop, Download, Loader2, Lock, Play, Sparkles, Square } from "lucide-react";
import { noteCursor } from "@/lib/openTabs";
import { lazy, Suspense, useCallback, useEffect, useMemo, useRef } from "react";
import { Group, Panel, Separator } from "react-resizable-panels";

import { ChartToggle, LazyChart, markChartOpen } from "@/components/chart/lazy";
import { MongoEditor, type MongoEditorHandle } from "@/components/editor/MongoEditor";
import { ErrorPanel } from "@/components/tabs/ErrorPanel";
import { ExplainButton } from "@/components/tabs/ExplainButton";
import { PlanTabButton } from "@/components/tabs/QueryTabView";
import { Button } from "@/components/ui/button";
import { ProdBadge, TbHide, TbText, Toolbar } from "@/components/ui/toolbar";
import { useHoldAfterRun } from "@/hooks/useClickHold";
import { api } from "@/lib/api";
import { loadAllMongo, stopLoadAllMongo, useChartState } from "@/lib/chartState";
import { registerChartToggle, registerTabActions, SHORTCUT_LABELS } from "@/lib/commands";
import type { ExplainMode } from "@/lib/explain";
import { notStopped } from "@/lib/plain/classify";
import { lineCol } from "@/lib/sql";
import type { DocResult } from "@/lib/types";
import { cn, formatCount } from "@/lib/utils";
import { keys } from "@/lib/keys";
import { type BarTask, useAiUi } from "@/stores/ai";
import { loadTables, nodeKey, tablesKey, useConnections, visibleDatabases } from "@/stores/connections";
import { seenOf } from "@/lib/place";
import { LOAD_ALL_LIMIT, type MongoTab, restoredCursors, type TabError, useTabs } from "@/stores/tabs";
import { useTransfers } from "@/stores/transfers";

import { DocsJson, DocsTable, useDocGrid, ValueResult } from "./DocsView";
import { tr } from "@/i18n";

const NO_NAMES: string[] = [];

const PlanPanel = lazy(() => import("@/components/explain/PlanPanel").then((m) => ({ default: m.PlanPanel })));
// Editing find results in place: loaded the first time an editable result shows.
const EditableDocs = lazy(() => import("./edit/EditableDocs").then((m) => ({ default: m.EditableDocs })));
const DocEditToolbar = lazy(() => import("./edit/EditableDocs").then((m) => ({ default: m.DocEditToolbar })));
// AI (1.9.0): find / aggregate from a sentence; loaded on first use.
const AiPromptBar = lazy(() => import("@/components/ai/AiPromptBar").then((m) => ({ default: m.AiPromptBar })));

/** Exports all documents of the active result's find / aggregate (run again). */
function exportResult(tab: MongoTab) {
  const entry = tab.results[Math.min(tab.activeResult, tab.results.length - 1)];
  if (entry?.result.kind !== "documents" || !tab.database) return;
  const m = /\bdb\s*\.\s*(?:getCollection\(\s*["']([^"']+)["']\s*\)|([\p{L}\p{N}_$]+))/u.exec(entry.statement);
  useTransfers.getState().openExport({
    kind: "mongoQuery",
    connId: tab.connId,
    database: tab.database,
    statement: entry.statement,
    name: m?.[1] ?? m?.[2] ?? "query",
    from: seenOf(entry.result.place),
  });
}

/** Documents in a collection, from the fast estimate (no filter, no scan). */
export async function countIn(tabId: string, database: string | null, collection: string): Promise<number | null> {
  if (!database) return null;
  return useTabs.getState().session(tabId, (sid) => api.mongoCount(sid, database, collection, null));
}

export function MongoQueryView({ tab, active }: { tab: MongoTab; active: boolean }) {
  const editor = useRef<MongoEditorHandle>(null);
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const allDatabases = useConnections((s) => s.databases[tab.connId]);
  const appInfo = useConnections((s) => s.appInfo);
  const connected = useConnections((s) => s.status[tab.connId]?.state === "connected");
  const collectionList = useConnections((s) =>
    tab.database ? s.tables[tablesKey(tab.connId, tab.database, null)] : undefined,
  );
  const collections = useMemo(() => collectionList?.map((c) => c.name) ?? NO_NAMES, [collectionList]);
  const databases = useMemo(() => {
    if (!cfg || !allDatabases) return allDatabases;
    const visible = visibleDatabases({ databases: { [cfg.id]: allDatabases }, appInfo }, cfg);
    return tab.database && !visible.includes(tab.database) ? [tab.database, ...visible] : visible;
  }, [cfg, allDatabases, appInfo, tab.database]);
  const { runMongo, cancel, setDatabase } = useTabs.getState();
  const prod = cfg?.environment === "prod";

  // Collection names for completion.
  useEffect(() => {
    if (connected && tab.database && !collectionList) {
      void loadTables(tab.connId, tab.database, null, nodeKey.db(tab.connId, tab.database));
    }
  }, [connected, tab.connId, tab.database, collectionList]);

  const execute = useCallback(async () => {
    const statements = editor.current?.collect() ?? [];
    if (statements.length === 0) return;
    const { confirmMongo } = await import("@/components/run/runCheck");
    if (!(await confirmMongo(prod, statements, (c) => countIn(tab.id, tab.database, c)))) return;
    void runMongo(tab.id, statements);
  }, [runMongo, tab.id, tab.database, prod]);

  const explain = useCallback(
    (mode: ExplainMode) => {
      const statements = editor.current?.collect();
      void import("@/components/explain/run").then((m) => m.explainMongo(tab.id, mode, statements));
    },
    [tab.id],
  );

  const aiBar = useAiUi((s) => s.bars[tab.id]);
  const openAi = useCallback((task: BarTask) => useAiUi.getState().openBar(tab.id, task === "slow" ? "explain" : task), [tab.id]);
  const getEditor = useCallback(() => editor.current, []);

  useEffect(
    () =>
      registerTabActions(tab.id, {
        run: () => void execute(),
        explain,
        insert: (text) => editor.current?.insert(text),
        currentText: () => editor.current?.currentText() ?? "",
        exportData: () => exportResult(useTabs.getState().tabs.find((t) => t.id === tab.id) as MongoTab),
        ai: openAi,
      }),
    [tab.id, execute, explain, openAi],
  );

  /** 出错了帮我改: the statement at the error (else at the cursor) and the error. */
  const fixError = useCallback(() => {
    const err = tab.error;
    const ed = editor.current;
    if (!err || !ed) return;
    const ctx = ed.aiContext();
    const st = ctx.statement;
    if (!st) return;
    const error = [err.message, err.detail && tr("mongo.detail", { detail: err.detail }), err.hint && tr("tabs.hintHint", { hint: err.hint })].filter(Boolean).join("\n");
    useAiUi.getState().openBar(tab.id, "fix", { sql: st.text, from: st.from, to: st.to, error });
  }, [tab.error, tab.id]);

  const shownError = tab.showPlan ? (tab.explain?.error ?? null) : tab.error;
  useEffect(() => {
    editor.current?.revealError(shownError?.docOffset ?? null);
  }, [shownError]);

  useEffect(() => {
    if (active) requestAnimationFrame(() => editor.current?.focus());
  }, [active]);

  const location = useMemo(
    () => (tab.error?.docOffset !== undefined ? lineCol(tab.text, tab.error.docOffset) : null),
    [tab.error, tab.text],
  );

  // Run comes back where Stop was, as in the SQL editor (QueryTabView).
  const runHold = useHoldAfterRun(tab.running, { of: tab.id, refocus: active ? () => editor.current?.focus() : undefined });

  return (
    <div className="flex h-full min-h-0 flex-col">
      <Toolbar prod={prod} className="px-2">
        {tab.running ? (
          <Button
            key="stop"
            size="sm"
            variant="secondary"
            onClick={() => void cancel(tab.id)}
            disabled={tab.cancelling}
            title={tr("tabs.stopRunningStatement")}
            className="min-w-[60px] group-data-[tb3]/tb:min-w-0"
          >
            {tab.cancelling ? <Loader2 className="animate-spin" /> : <Square className="fill-current text-destructive" />}
            <TbText step={3}>{tr("tabs.stop")}</TbText>
          </Button>
        ) : (
          <Button key="run" size="sm" onClick={() => void execute()} hold={runHold} title={tr("mongo.runStatementCursorSelectedText")} className="min-w-[60px] group-data-[tb3]/tb:min-w-0">
            <Play className="fill-current" />
            <TbText step={3}>{tr("common.run")}</TbText>
          </Button>
        )}
        <TbHide className="text-xs text-faint-foreground">{tab.running ? tr("mongo.running") : keys("⌘↵")}</TbHide>
        <ExplainButton disabled={tab.running} onExplain={explain} analyzeLabel={tr("mongo.actualRun")} />
        <Button size="sm" variant="ghost" onClick={() => openAi("generate")} title={tr("mongo.describeSentenceLetAIWrite", { ai_ask: SHORTCUT_LABELS.ai_ask })}>
          <Sparkles />
          <TbText>AI</TbText>
        </Button>
        <div className="ml-auto flex min-w-0 items-center gap-2 text-xs text-muted-foreground">
          {prod && <ProdBadge />}
          <span className="truncate" title={cfg?.name} data-tb-keep="80">
            {cfg?.name}
          </span>
          {databases && databases.length > 0 && (
            <label className="relative flex items-center">
              <select
                value={tab.database ?? ""}
                onChange={(e) => void setDatabase(tab.id, e.target.value)}
                className="h-6 appearance-none rounded-md border border-border bg-transparent pr-6 pl-2 text-xs text-foreground hover:bg-hover"
                title={tr("mongo.databaseDbPoints")}
              >
                {!tab.database && (
                  <option value="" disabled>
                    {tr("mongo.chooseDatabase")}</option>
                )}
                {databases.map((d) => (
                  <option key={d} value={d}>
                    {d}
                  </option>
                ))}
              </select>
              <ChevronDown className="pointer-events-none absolute right-1.5 size-3" />
            </label>
          )}
        </div>
      </Toolbar>
      {aiBar && cfg && (
        <Suspense fallback={null}>
          <AiPromptBar tabId={tab.id} connId={tab.connId} database={tab.database} kind="mongodb" prod={!!prod} request={aiBar} editor={getEditor} />
        </Suspense>
      )}

      <Group orientation="vertical" className="min-h-0 flex-1">
        <Panel defaultSize="40%" minSize={60}>
          <MongoEditor
            ref={editor}
            value={tab.text}
            collections={collections}
            onChange={(text) => useTabs.getState().updateText(tab.id, text)}
            onRun={() => void execute()}
            autoFocus
            cursor={restoredCursors.get(tab.id)}
            onCursor={(c) => noteCursor(tab.id, c)}
          />
        </Panel>
        <Separator className="resize-handle" />
        <Panel minSize={60}>
          <MongoResults
            tab={tab}
            location={location}
            onLocate={() => editor.current?.revealError(tab.error?.docOffset ?? null, true)}
            onFix={fixError}
            onExplain={explain}
            onLocatePlanError={(offset) => editor.current?.revealError(offset, true)}
          />
        </Panel>
      </Group>
    </div>
  );
}

function resultLabel(r: DocResult, statement: string, i: number): string {
  const method = /\.(\w+)\s*\(/.exec(statement)?.[1];
  if (r.kind === "documents") return `${method ?? tr("dataDiff.results")} ${i + 1}`;
  return method ?? r.message ?? tr("tabs.done");
}

/** What the strip above the results calls the error of the run. */
export function ErrorLabel({ error }: { error: TabError }) {
  return (
    <>
      {error.cancelled ? <CircleStop className="size-3" /> : <AlertTriangle className="size-3" />}
      {error.cancelled ? tr("layout.stopped") : notStopped(error.code) ? tr("tabs.notStopped") : tr("tabs.error")}
    </>
  );
}

function MongoResults({
  tab,
  location,
  onLocate,
  onFix,
  onExplain,
  onLocatePlanError,
}: {
  tab: MongoTab;
  location: { line: number; col: number } | null;
  onLocate: () => void;
  onFix: () => void;
  onExplain: (mode: ExplainMode) => void;
  onLocatePlanError: (offset: number) => void;
}) {
  const { patchTab, loadMoreMongo } = useTabs.getState();
  const { results, error } = tab;
  const count = results.length + (error ? 1 : 0);
  const showError = !!error && (tab.activeResult >= results.length || results.length === 0);
  const index = Math.min(tab.activeResult, results.length - 1);
  const entry = showError ? null : (results[index] ?? null);
  const isLast = index === results.length - 1;
  const docs = entry?.result.kind === "documents" ? entry.result.docs : NO_NAMES;
  const grid = useDocGrid(docs, entry?.result.elapsedMs ?? 0, entry?.result.hasMore ?? false);

  const plan = tab.showPlan && tab.explain;
  const isDocs = entry?.result.kind === "documents";
  const [chart, setChart] = useChartState(
    tab.id,
    `r${index}`,
    isDocs ? { statement: entry?.statement, connId: tab.connId, kind: "mongodb" } : null,
  );
  const chartOn = chart.show && isDocs && !plan && !showError;
  const toggleChart = useCallback(() => {
    if (!isDocs) return;
    if (!chart.show) markChartOpen();
    setChart({ ...chart, show: !chart.show });
  }, [isDocs, chart, setChart]);
  useEffect(() => registerChartToggle(tab.id, toggleChart), [tab.id, toggleChart]);
  // A collection page's "chart all documents": load the rest as soon as the first are in.
  const firstResult = entry?.result;
  useEffect(() => {
    if (!tab.autoLoadAll || tab.running || tab.loadingMore) return;
    if (firstResult?.kind === "documents" && firstResult.hasMore && isLast) void loadAllMongo(tab.id);
    if (firstResult || tab.error) patchTab(tab.id, { autoLoadAll: false });
  }, [tab.autoLoadAll, tab.running, tab.loadingMore, tab.error, tab.id, firstResult, isLast, patchTab]);

  let body: React.ReactNode;
  if (plan) {
    body = (
      <Suspense fallback={<div className="flex h-full items-center justify-center text-xs text-faint-foreground">{tr("tabs.loading")}</div>}>
        <PlanPanel tab={tab} kind="mongodb" onExplain={onExplain} onLocateError={onLocatePlanError} />
      </Suspense>
    );
  } else if (chartOn && entry?.result.kind === "documents") {
    const r = entry.result;
    const n = formatCount(r.docs.length);
    const coll = /\bdb\s*\.\s*(?:getCollection\(\s*["']([^"']+)["']\s*\)|([\p{L}\p{N}_$]+))/u.exec(entry.statement);
    body = (
      <LazyChart
        result={grid.result}
        state={chart}
        onChange={setChart}
        exportName={`${coll?.[1] ?? coll?.[2] ?? "mongo"}-chart`}
        partial={
          r.hasMore && isLast
            ? {
                text: tr("mongo.onlyLoadedDocumentsChartedThere", { n }),
                onLoadAll: r.docs.length < LOAD_ALL_LIMIT ? () => void loadAllMongo(tab.id) : undefined,
                loadAllTitle: tr("mongo.readRemainingDocumentsChartThem", { LOAD_ALL_LIMIT: formatCount(LOAD_ALL_LIMIT) }),
                loading: tab.loadingMore === "all",
                onStop: () => stopLoadAllMongo(tab.id),
              }
            : null
        }
      />
    );
  } else if (showError && error) {
    body = <ErrorPanel error={error} location={location} onLocate={onLocate} onFix={error.cancelled || notStopped(error.code) ? undefined : onFix} />;
  } else if (entry?.result.kind === "documents") {
    const r = entry.result;
    body = (
      <>
        {r.source ? (
          <Suspense fallback={null}>
            <EditableDocs
              listKey={`${tab.id}#${index}`}
              tabId={tab.id}
              source={r.source}
              docs={r.docs}
              parsed={grid.parsed}
              mode={tab.view}
            />
          </Suspense>
        ) : tab.view === "table" ? (
          <DocsTable grid={grid} />
        ) : (
          <DocsJson docs={grid.parsed} />
        )}
        {r.hasMore && isLast ? (
          <div className="pointer-events-none absolute inset-x-0 bottom-3 flex justify-center">
            <Button
              variant="secondary"
              size="sm"
              className="pointer-events-auto rounded-full px-3 shadow-popover"
              disabled={!!tab.loadingMore}
              onClick={() => void loadMoreMongo(tab.id)}
            >
              {tab.loadingMore && <Loader2 className="animate-spin" />}
              {tr("mongo.loadedLoadMore", { docsCount: formatCount(r.docs.length) })}</Button>
          </div>
        ) : r.message ? (
          <div className="pointer-events-none absolute inset-x-0 bottom-3 flex justify-center">
            <span className="rounded-full border border-border bg-popover px-3 py-1 text-xs text-muted-foreground shadow-popover">
              {r.message}
            </span>
          </div>
        ) : null}
      </>
    );
  } else if (entry) {
    body = <ValueResult result={entry.result} />;
  } else {
    body = (
      <div className="flex h-full flex-col items-center justify-center gap-1 text-xs text-faint-foreground">
        {tab.running ? (
          tr("common.running")
        ) : (
          <>
            <span>{tr("tabs.resultsAppearHere")}</span>
            <span>{tr("mongo.supportsFindAggregateCountDocumentsD")}</span>
          </>
        )}
      </div>
    );
  }

  const showToggle = entry?.result.kind === "documents" && !plan;
  const editSource = showToggle ? entry?.result.source : undefined;
  const readOnlyWhy = showToggle && !editSource ? (entry?.result.readOnly ?? tr("mongo.theseArentDocumentsCollectionRead")) : null;

  return (
    <div className="flex h-full min-h-0 flex-col">
      {(count > 1 || showToggle || tab.explain) && (
        <div className="flex h-7 shrink-0 items-center gap-0.5 border-b border-border px-1.5">
          <div className="flex min-w-0 flex-1 items-center gap-0.5 overflow-x-auto [scrollbar-width:none]">
            {tab.explain && (
              <PlanTabButton
                active={!!plan}
                running={!!tab.explain.running}
                failed={!!tab.explain.error && !tab.explain.error.cancelled}
                onClick={() => patchTab(tab.id, { showPlan: true })}
              />
            )}
            {count === 1 && entry && plan && (
              <button
                onClick={() => patchTab(tab.id, { activeResult: 0, showPlan: false })}
                className="flex h-5 shrink-0 items-center gap-1 rounded-[5px] px-2 text-xs text-muted-foreground hover:bg-hover hover:text-foreground"
              >
                {resultLabel(entry.result, entry.statement, 0)}
              </button>
            )}
            {count > 1 &&
              results.map((r, i) => (
                <button
                  key={i}
                  onClick={() => patchTab(tab.id, { activeResult: i, showPlan: false })}
                  className={cn(
                    "flex h-5 shrink-0 items-center gap-1 rounded-[5px] px-2 text-xs text-muted-foreground hover:bg-hover hover:text-foreground",
                    !plan && !showError && i === index && "bg-active text-foreground",
                  )}
                  title={r.statement}
                >
                  {resultLabel(r.result, r.statement, i)}
                  {r.result.kind === "documents" && (
                    <span className="text-[10.5px] text-faint-foreground tabular-nums">
                      {formatCount(r.result.docs.length)}
                      {r.result.hasMore ? "+" : ""}
                    </span>
                  )}
                </button>
              ))}
            {error && (count > 1 || plan) && (
              <button
                onClick={() => patchTab(tab.id, { activeResult: results.length, showPlan: false })}
                className={cn(
                  "flex h-5 shrink-0 items-center gap-1 rounded-[5px] px-2 text-xs hover:bg-hover",
                  error.cancelled ? "text-muted-foreground" : "text-destructive",
                  !plan && showError && "bg-active",
                )}
              >
                <ErrorLabel error={error} />
              </button>
            )}
          </div>
          {showToggle && (
            <div className="flex shrink-0 items-center gap-2 pl-2">
              {editSource && !chartOn && (
                <Suspense fallback={null}>
                  <div className="flex items-center gap-1 [&_button]:h-5 [&_button]:text-xs">
                    <DocEditToolbar listKey={`${tab.id}#${index}`} tabId={tab.id} mode={tab.view} busy={tab.running} />
                  </div>
                  <div className="h-4 w-px bg-border" />
                </Suspense>
              )}
              {readOnlyWhy && (
                <span
                  className="flex min-w-0 max-w-[560px] items-center gap-1 truncate rounded bg-muted px-1.5 py-px text-[10.5px] text-muted-foreground"
                  title={readOnlyWhy}
                >
                  <Lock className="size-2.5 shrink-0" />
                  <span className="truncate">{tr("mongo.readOnly", { readOnlyWhy })}</span>
                </span>
              )}
              <Button
                variant="ghost"
                size="sm"
                className="h-5 px-1.5 text-xs"
                title={tr("mongo.runFindAggregateAgainExport", { export: SHORTCUT_LABELS.export })}
                onClick={() => exportResult(tab)}
              >
                <Download />
                {tr("sidebar.export")}</Button>
              <ChartToggle
                show={chartOn}
                onChange={(show) => setChart({ ...chart, show })}
                extra={{
                  options: [
                    { value: "table", label: tr("explain.table") },
                    { value: "json", label: "JSON" },
                  ],
                  value: tab.view,
                  onChange: (view) => patchTab(tab.id, { view: view as MongoTab["view"] }),
                }}
              />
            </div>
          )}
        </div>
      )}
      <div className="relative min-h-0 flex-1">{body}</div>
    </div>
  );
}
