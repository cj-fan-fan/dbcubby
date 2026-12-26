import {
  AlertTriangle,
  ChevronDown,
  CircleStop,
  Diff,
  Download,
  GitCommitHorizontal,
  ListChecks,
  ListEnd,
  ListTree,
  Loader2,
  Lock,
  PencilLine,
  Pin,
  PinOff,
  Play,
  Plus,
  SkipForward,
  Sparkles,
  Square,
} from "lucide-react";
import { noteCursor } from "@/lib/openTabs";
import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Group, Panel, Separator } from "react-resizable-panels";

import { ChartToggle, LazyChart, markChartOpen } from "@/components/chart/lazy";
import { SqlEditor, type SqlEditorHandle } from "@/components/editor/SqlEditor";
import { QueryResultGrid } from "@/components/grid/QueryResultGrid";
import { ResultGrid } from "@/components/grid/ResultGrid";
import { Button } from "@/components/ui/button";
import { ProdBadge, TbGroup, TbText, Toolbar } from "@/components/ui/toolbar";
import { type ClickHold, useHoldAfterRun } from "@/hooks/useClickHold";
import { movePinnedChart, useChartState } from "@/lib/chartState";
import { registerChartToggle, registerTabActions, SHORTCUT_LABELS, tabActions } from "@/lib/commands";
import type { ExplainMode } from "@/lib/explain";
import { editsCount, resultModel } from "@/lib/resultEdit";
import { lineCol } from "@/lib/sql";
import type { CompletionTable, QueryResult, TableLink } from "@/lib/types";
import { cn, formatCount } from "@/lib/utils";
import { type BarTask, useAiUi } from "@/stores/ai";
import { schemasKey, useConnections, visibleDatabases } from "@/stores/connections";
import { useNotes } from "@/stores/notes";
import { LOAD_ALL_LIMIT, movedWhy, type QueryTab, type ResultEdit, restoredCursors, resultMoved, txOpen, useTabs } from "@/stores/tabs";
import { useResultCompare } from "@/stores/resultCompare";
import { queryExport, useTransfers } from "@/stores/transfers";

import { EditActions, SaveErrorBanner } from "./EditActions";
import { ErrorPanel } from "./ErrorPanel";
import { ExplainButton } from "./ExplainButton";
import { Banner, CommitModeSwitch, TxBanner, TxButtons } from "./TxControls";
import { locale, tr, trx } from "@/i18n";

const NO_LINKS: TableLink[] = [];
const NO_TABLES: CompletionTable[] = [];

// Execution plans: the views and the logic load the first time a plan is asked for.
const PlanPanel = lazy(() => import("@/components/explain/PlanPanel").then((m) => ({ default: m.PlanPanel })));
// AI helpers and 核对 (1.9.0): loaded the first time they are opened.
const AiPromptBar = lazy(() => import("@/components/ai/AiPromptBar").then((m) => ({ default: m.AiPromptBar })));
const CheckPanel = lazy(() => import("@/components/ai/CheckPanel").then((m) => ({ default: m.CheckPanel })));

export function QueryTabView({ tab, active }: { tab: QueryTab; active: boolean }) {
  const editor = useRef<SqlEditorHandle>(null);
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const allDatabases = useConnections((s) => s.databases[tab.connId]);
  const appInfo = useConnections((s) => s.appInfo);
  const databases = useMemo(() => {
    if (!cfg || !allDatabases) return allDatabases;
    const visible = visibleDatabases({ databases: { [cfg.id]: allDatabases }, appInfo }, cfg);
    // Keep the tab's own database listed even when it is a hidden system database.
    return tab.database && !visible.includes(tab.database) ? [tab.database, ...visible] : visible;
  }, [cfg, allDatabases, appInfo, tab.database]);
  const completion = useConnections((s) =>
    tab.database ? s.completion[schemasKey(tab.connId, tab.database)] : undefined,
  );
  const links = useConnections((s) => (tab.database ? s.links[schemasKey(tab.connId, tab.database)] : undefined));
  // Column notes in the completion list (loaded once per database, in the background).
  const notes = useNotes((s) => (tab.database ? s.briefs[`${tab.connId}\u0000${tab.database}`] : undefined));
  useEffect(() => {
    if (tab.database) useNotes.getState().brief(tab.connId, tab.database);
  }, [tab.connId, tab.database]);
  const { run, cancel, updateSql, setDatabase, setCommitMode } = useTabs.getState();

  const execute = useCallback(() => {
    const req = editor.current?.collect();
    if (req && req.statements.length > 0) void run(tab.id, req.statements);
  }, [run, tab.id]);

  const executeAll = useCallback(() => {
    const req = editor.current?.collectAll();
    if (req && req.statements.length > 0) void run(tab.id, req.statements);
  }, [run, tab.id]);

  const explain = useCallback(
    (mode: ExplainMode) => {
      // The statement under the cursor now, before the module loads.
      const statements = editor.current?.collect().statements;
      void import("@/components/explain/run").then((m) => m.explainQuery(tab.id, mode, statements));
    },
    [tab.id],
  );

  const aiBar = useAiUi((s) => s.bars[tab.id]);
  const checkNonce = useAiUi((s) => s.checks[tab.id]);
  const openAi = useCallback((task: BarTask) => useAiUi.getState().openBar(tab.id, task), [tab.id]);
  const getEditor = useCallback(() => editor.current, []);

  useEffect(
    () =>
      registerTabActions(tab.id, {
        run: execute,
        runAll: executeAll,
        explain,
        insert: (text) => editor.current?.insert(text),
        currentText: () => editor.current?.currentText() ?? "",
        format: () => void editor.current?.format(),
        ai: openAi,
        check: () => useAiUi.getState().openCheck(tab.id),
      }),
    [tab.id, execute, executeAll, explain, openAi],
  );

  /** 出错了帮我改: the statement that failed (at the error, else at the cursor) and the error. */
  const fixError = useCallback(() => {
    const err = tab.error;
    const ed = editor.current;
    if (!err || !ed) return;
    const all = ed.statements();
    const ctx = ed.aiContext();
    const at = err.docOffset ?? ctx.selection.from;
    let st = all.find((x, i) => at >= x.from && (i + 1 >= all.length || at < all[i + 1].from)) ?? null;
    if (!st && ctx.statement) st = { sql: ctx.statement.text, from: ctx.statement.from };
    if (!st) return;
    const text = st.sql;
    const error = [err.message, err.detail && tr("tabs.detailsDetail", { detail: err.detail }), err.hint && tr("tabs.hintHint", { hint: err.hint }), err.code && tr("tabs.code", { code: err.code }), typeof err.data?.context === "string" && tr("tabs.context", { context: err.data.context })]
      .filter(Boolean)
      .join("\n");
    useAiUi.getState().openBar(tab.id, "fix", { sql: text, from: st.from, to: st.from + text.length, error });
  }, [tab.error, tab.id]);

  // The error shown below the editor (results or plan) is the one marked in it.
  const shownError = tab.showPlan ? (tab.explain?.error ?? null) : tab.error;
  useEffect(() => {
    editor.current?.revealError(shownError?.docOffset ?? null);
  }, [shownError]);

  useEffect(() => {
    if (active) requestAnimationFrame(() => editor.current?.focus());
  }, [active]);

  const location = useMemo(
    () => (tab.error?.docOffset !== undefined ? lineCol(tab.sql, tab.error.docOffset) : null),
    [tab.error, tab.sql],
  );

  const prod = cfg?.environment === "prod";
  const kind = cfg?.kind ?? "sqlite";
  const busy = tab.running || tab.txBusy || tab.saving;
  // Run comes back where Stop was: a second click meant for Stop doesn't run the statement again.
  // Stop and Run are two elements (their own keys), so a press on Stop released on Run isn't a
  // click on Run, and Return or Space on the Stop that had the focus doesn't run it; the focus
  // goes back to the editor. Run All (greyed while it runs, not replaced) and 跳过并继续 (back in
  // the same place when the next statement fails at once) are held the same way.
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
            {tab.cancelling ? (
              <Loader2 className="animate-spin" />
            ) : (
              <Square className="fill-current text-destructive" />
            )}
            <TbText step={3}>{tr("tabs.stop")}</TbText>
          </Button>
        ) : (
          <Button
            key="run"
            size="sm"
            onClick={execute}
            hold={runHold}
            disabled={tab.txBusy || tab.saving}
            title={tr("tabs.runStatementCursorSelectedText", { run: SHORTCUT_LABELS.run })}
            className="min-w-[60px] group-data-[tb3]/tb:min-w-0"
          >
            <Play className="fill-current" />
            <TbText step={3}>{tr("common.run")}</TbText>
          </Button>
        )}
        <Button
          size="sm"
          variant="ghost"
          onClick={executeAll}
          hold={runHold}
          disabled={busy}
          title={tr("tabs.runEveryStatementEditorOrder", { run_all: SHORTCUT_LABELS.run_all })}
        >
          <ListEnd />
          <TbText>{tr("palette.runAll")}</TbText>
        </Button>
        <ExplainButton disabled={busy} onExplain={explain} />
        <Button
          size="sm"
          variant="ghost"
          onClick={() => openAi("generate")}
          title={tr("tabs.describeWhatWantAIWrites", { ai_ask: SHORTCUT_LABELS.ai_ask })}
        >
          <Sparkles />
          <TbText>AI</TbText>
        </Button>
        <Button
          size="sm"
          variant="ghost"
          onClick={() => useAiUi.getState().openCheck(tab.id)}
          title={tr("tabs.checkSQLEditorAgainstRules")}
        >
          <ListChecks />
          <TbText>{tr("tabs.check")}</TbText>
        </Button>
        <TbGroup>
          <div className="mx-1 h-4 w-px bg-border" />
          <CommitModeSwitch
            mode={tab.commitMode}
            disabled={busy}
            onChange={(m) => void setCommitMode(tab.id, m)}
          />
          <TxButtons tab={tab} busy={busy} />
        </TbGroup>
        <div className="ml-auto flex min-w-0 items-center gap-2 text-xs text-muted-foreground">
          {prod && <ProdBadge />}
          <span className="truncate" title={cfg?.name} data-tb-keep="all">
            {cfg?.name}
          </span>
          {databases && databases.length > 0 && (
            <label className="relative flex items-center">
              <select
                value={tab.database ?? ""}
                onChange={(e) => void setDatabase(tab.id, e.target.value)}
                className="h-6 appearance-none rounded-md border border-border bg-transparent pr-6 pl-2 text-xs text-foreground hover:bg-hover"
                title={tr("tabs.database")}
              >
                {!tab.database && (
                  <option value="" disabled>
                    {tr("tabs.chooseDatabase")}</option>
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

      <TxBanner tab={tab} busy={busy} />
      {aiBar && cfg && (
        <Suspense fallback={null}>
          <AiPromptBar
            tabId={tab.id}
            connId={tab.connId}
            database={tab.database}
            kind={kind}
            prod={prod}
            request={aiBar}
            editor={getEditor}
          />
        </Suspense>
      )}

      <Group orientation="vertical" className="min-h-0 flex-1">
        <Panel defaultSize="42%" minSize={60} className="flex flex-col">
          <div className="min-h-0 flex-1">
          <SqlEditor
            ref={editor}
            value={tab.sql}
            kind={kind}
            tables={completion ?? NO_TABLES}
            notes={notes}
            links={links ?? NO_LINKS}
            onChange={(sql) => updateSql(tab.id, sql)}
            onRun={execute}
            onRunAll={executeAll}
            autoFocus
            cursor={restoredCursors.get(tab.id)}
            onCursor={(c) => noteCursor(tab.id, c)}
          />
          </div>
          {checkNonce !== undefined && (
            <Suspense fallback={null}>
              <CheckPanel
                tabId={tab.id}
                connId={tab.connId}
                database={tab.database}
                kind={kind}
                nonce={checkNonce}
                editor={getEditor}
              />
            </Suspense>
          )}
        </Panel>
        <Separator className="resize-handle" />
        <Panel minSize={60}>
          <ResultArea
            tab={tab}
            location={location}
            onLocate={() => editor.current?.revealError(tab.error?.docOffset ?? null, true)}
            onFix={fixError}
            onExplain={explain}
            onLocatePlanError={(offset) => editor.current?.revealError(offset, true)}
            runHold={runHold}
          />
        </Panel>
      </Group>
    </div>
  );
}

/** A multi-statement run stopped at an error: skip it and run the rest. When the next statement
 *  fails at once, the bar comes back with the button in the same place: held like Run (`hold`),
 *  so a double-click doesn't skip that error unread too. */
function PendingBar({ tab, hold }: { tab: QueryTab; hold: ClickHold }) {
  const { skipAndContinue } = useTabs.getState();
  const p = tab.pending;
  if (!p || tab.running) return null;
  const total = p.statements.length;
  const rest = total - p.failed - 1;
  const aborted = tab.tx?.status === "failed";
  return (
    <div className="flex h-8 shrink-0 items-center gap-2 border-b border-border bg-muted/50 px-3 text-xs">
      <AlertTriangle className="size-3.5 shrink-0 text-destructive" />
      <span className="truncate">
        {tr("tabs.statementFailedStoppedAfterDidnt", { failed: p.failed + 1, total, rest })}{aborted && <span className="text-destructive">{tr("tabs.transactionWasAbortedRollBack")}</span>}
      </span>
      <Button
        size="sm"
        variant="secondary"
        className="ml-auto shrink-0"
        disabled={aborted || tab.txBusy}
        hold={hold}
        onClick={() => void skipAndContinue(tab.id)}
        title={aborted ? tr("tabs.transactionAborted") : tr("tabs.skipFailedStatementRunRest")}
      >
        <SkipForward />
        {tr("tabs.skipContinue")}</Button>
    </div>
  );
}

/** A pinned result's label: the start of its statement. */
function pinLabel(r: QueryResult): string {
  const sql = (r.sql ?? "").replace(/\s+/g, " ").trim();
  if (!sql) return tr("tabs.pinnedResult");
  return sql.length > 24 ? `${sql.slice(0, 24)}…` : sql;
}

/** Export file name of a result's chart: the start of its statement. */
function chartFileName(r: QueryResult): string {
  const m = /\bfrom\s+([\w."`]+)/i.exec(r.sql ?? "");
  return m ? `${m[1].replace(/["`]/g, "")}-chart` : "chart";
}

/** Short label of a result for the sub-tab strip. */
function resultLabel(r: QueryResult, i: number): string {
  if (r.isQuery) return tr("tabs.result", { index: i + 1 });
  if (r.rowsAffected !== null) return tr("layout.rowsAffected", { rowsAffected: formatCount(r.rowsAffected) });
  return r.message ?? tr("tabs.done");
}

function ResultArea({
  tab,
  location,
  onLocate,
  onFix,
  onExplain,
  onLocatePlanError,
  runHold,
}: {
  tab: QueryTab;
  location: { line: number; col: number } | null;
  onLocate: () => void;
  onFix: () => void;
  onExplain: (mode: ExplainMode) => void;
  onLocatePlanError: (offset: number) => void;
  runHold: ClickHold;
}) {
  const { setActiveResult, loadMore, stopLoadAll, patchTab, pinResult, unpinResult, showPinned } = useTabs.getState();
  const dialect = useConnections((s) => s.configs.find((c) => c.id === tab.connId)?.kind);
  const { results, error } = tab;
  const pinned = tab.pinned ?? [];
  const pin = pinned.find((p) => p.id === tab.pinnedActive) ?? null;
  const [pinNotice, setPinNotice] = useState<string | null>(null);
  // 加载更多 and 全部加载 come back where Stop was: a second click meant for Stop doesn't read on.
  const loadHold = useHoldAfterRun(tab.loadingMore === "all", { of: tab.id });
  const count = results.length + (error ? 1 : 0);
  const showError = !pin && !!error && (tab.activeResult >= results.length || results.length === 0);
  const index = Math.min(tab.activeResult, results.length - 1);
  const result = showError || pin ? null : (results[index] ?? null);
  const isLast = index === results.length - 1;
  const exportTarget = result ? queryExport(tab, result) : null;
  const exportAll = exportTarget ? () => useTransfers.getState().openExport(exportTarget) : undefined;

  const plan = tab.showPlan && tab.explain;
  const re = !showError && result?.isQuery ? (tab.resultEdits[index] ?? null) : null;

  // 表格 / 图表 of the shown result (pinned ones too); saved with the favorite it came from.
  const charted = pin ? pin.result : result?.isQuery ? result : null;
  const [chart, setChart] = useChartState(
    tab.id,
    pin ? `p:${pin.id}` : `r${index}`,
    charted ? { statement: charted.sql, connId: tab.connId, kind: dialect } : null,
  );
  const chartOn = chart.show && !!charted && !plan;
  const toggleChart = useCallback(() => {
    if (!charted) return;
    if (!chart.show) markChartOpen();
    setChart({ ...chart, show: !chart.show });
  }, [charted, chart, setChart]);
  useEffect(() => registerChartToggle(tab.id, toggleChart), [tab.id, toggleChart]);
  // A table's "chart all rows": load the rest as soon as the first rows are in.
  useEffect(() => {
    if (!tab.autoLoadAll || tab.running || tab.loadingMore) return;
    if (result?.hasMore && isLast) void loadMore(tab.id, true);
    if (result || tab.error) patchTab(tab.id, { autoLoadAll: false });
  }, [tab.autoLoadAll, tab.running, tab.loadingMore, tab.error, tab.id, result, isLast, loadMore, patchTab]);
  const editing = re?.info ? (re as ResultEdit & { info: NonNullable<ResultEdit["info"]> }) : null;
  let body: React.ReactNode;
  if (plan) {
    body = (
      <Suspense fallback={<div className="flex h-full items-center justify-center text-xs text-faint-foreground">{tr("tabs.loading")}</div>}>
        <PlanPanel tab={tab} kind={dialect ?? "sqlite"} onExplain={onExplain} onLocateError={onLocatePlanError} />
      </Suspense>
    );
  } else if (chartOn && charted) {
    const n = formatCount(charted.rows.length);
    const more = !pin && result?.hasMore && isLast;
    // Rows were cut off (shown first N only, or loaded only partly when pinned).
    const cut = !more && charted.capped && charted.message;
    body = (
      <LazyChart
        result={charted}
        state={chart}
        onChange={setChart}
        exportName={chartFileName(charted)}
        partial={
          more
            ? {
                text: tr("tabs.onlyLoadedRowsChartedThere", { n }),
                onLoadAll: charted.rows.length < LOAD_ALL_LIMIT ? () => void loadMore(tab.id, true) : undefined,
                loadAllTitle: tr("tabs.readRemainingRowsChartThem", { LOAD_ALL_LIMIT: formatCount(LOAD_ALL_LIMIT) }),
                loading: tab.loadingMore === "all",
                onStop: () => stopLoadAll(tab.id),
              }
            : cut
              ? { text: tr("tabs.onlyLoadedRowsCharted", { n, message: charted.message }) }
              : null
        }
      />
    );
  } else if (pin) {
    body = (
      <>
        <ResultGrid result={pin.result} dialect={dialect} />
        {pin.result.message && (
          <div className="pointer-events-none absolute inset-x-0 bottom-3 flex justify-center">
            <span className="rounded-full border border-border bg-popover px-3 py-1 text-xs text-muted-foreground shadow-popover">
              {pin.result.message}
            </span>
          </div>
        )}
      </>
    );
  } else if (showError && error) {
    body = <ErrorPanel error={error} location={location} onLocate={onLocate} onFix={error.cancelled ? undefined : onFix} />;
  } else if (result?.isQuery) {
    body = (
      <>
        {editing ? (
          <QueryResultGrid
            tabId={tab.id}
            index={index}
            result={result}
            edit={editing}
            saving={tab.saving}
            saveError={tab.saveError}
            dialect={dialect ?? "sqlite"}
            onExportAll={exportAll}
          />
        ) : (
          <ResultGrid result={result} dialect={dialect} onExportAll={exportAll} />
        )}
        {result.hasMore && isLast ? (
          <div className="pointer-events-none absolute inset-x-0 bottom-3 flex justify-center">
            {tab.loadingMore === "all" ? (
              <Button
                key="stop"
                variant="secondary"
                size="sm"
                className="pointer-events-auto rounded-full px-3 shadow-popover"
                onClick={() => stopLoadAll(tab.id)}
                title={tr("tabs.stopAfterBatchBeingRead")}
              >
                <Loader2 className="animate-spin" />
                {tr("tabs.loadedStop", { rowsCount: formatCount(result.rows.length) })}</Button>
            ) : (
              <span className="pointer-events-auto flex overflow-hidden rounded-full shadow-popover">
                <Button
                  variant="secondary"
                  size="sm"
                  className="rounded-none pl-3 pr-2"
                  hold={loadHold}
                  disabled={!!tab.loadingMore}
                  onClick={() => void loadMore(tab.id)}
                  title={tr("tabs.read1000MoreRows")}
                >
                  {tab.loadingMore && <Loader2 className="animate-spin" />}
                  {tr("tabs.loadedLoadMore", { rowsCount: formatCount(result.rows.length) })}</Button>
                {result.rows.length < LOAD_ALL_LIMIT && (
                  <Button
                    variant="secondary"
                    size="sm"
                    className="rounded-none border-l border-border pl-2 pr-3"
                    hold={loadHold}
                    disabled={!!tab.loadingMore}
                    onClick={() => void loadMore(tab.id, true)}
                    title={tr("tabs.readRemaining", { LOAD_ALL_LIMIT: formatCount(LOAD_ALL_LIMIT) })}
                  >
                    {tr("tabs.loadAll")}</Button>
                )}
              </span>
            )}
          </div>
        ) : result.message ? (
          <div className="pointer-events-none absolute inset-x-0 bottom-3 flex justify-center">
            <span className="rounded-full border border-border bg-popover px-3 py-1 text-xs text-muted-foreground shadow-popover">
              {result.message}
            </span>
          </div>
        ) : null}
      </>
    );
  } else if (result) {
    body = (
      <div className="flex h-full flex-col items-center justify-center gap-1 text-muted-foreground">
        <div className="text-[13px] text-foreground">
          {result.rowsAffected !== null
            ? tr("layout.rowsAffected", { rowsAffected: formatCount(result.rowsAffected) })
            : tr("tabs.succeeded", { message: result.message ?? tr("tabs.statement") })}
        </div>
        {tab.lastRun && tab.lastRun.statements > 1 && (
          <div className="text-xs">{tr("tabs.ranStatements", { statements: tab.lastRun.statements })}</div>
        )}
      </div>
    );
  } else {
    body = (
      <div className="flex h-full items-center justify-center text-xs text-faint-foreground">
        {tab.running ? tr("layout.running") : tr("tabs.resultsAppearHere")}
      </div>
    );
  }

  return (
    <div className="flex h-full min-h-0 flex-col">
      <PendingBar tab={tab} hold={runHold} />
      {(count > 1 || result?.isQuery || tab.explain || pinned.length > 0) && (
        <div className="flex h-7 shrink-0 items-center gap-0.5 overflow-x-auto border-b border-border px-1.5 [scrollbar-width:none]">
          {tab.explain && (
            <PlanTabButton
              active={!!plan}
              running={!!tab.explain.running}
              failed={!!tab.explain.error && !tab.explain.error.cancelled}
              onClick={() => patchTab(tab.id, { showPlan: true })}
            />
          )}
          {pinned.map((p) => (
            <button
              key={p.id}
              onClick={() => showPinned(tab.id, p.id)}
              onAuxClick={(e) => e.button === 1 && unpinResult(tab.id, p.id)}
              className={cn(
                "flex h-5 shrink-0 items-center gap-1 rounded-[5px] px-2 text-xs text-muted-foreground hover:bg-hover hover:text-foreground",
                !plan && pin?.id === p.id && "bg-active text-foreground",
              )}
              title={tr("tabs.pinnedColumnsRows", { time: new Date(p.at).toLocaleTimeString(locale(), { hour12: false }), columnsCount: p.result.columns.length, rowsCount: formatCount(p.result.rows.length), sqlPart: p.result.sql ? `\n${p.result.sql.slice(0, 300)}` : "" })}
            >
              <Pin className="size-3" />
              {pinLabel(p.result)}
              <span className="text-[10.5px] text-faint-foreground tabular-nums">{formatCount(p.result.rows.length)}</span>
            </button>
          ))}
          {pinned.length > 0 && count > 0 && <span className="mx-1 h-3.5 w-px shrink-0 bg-border" />}
          {count === 1 && pinned.length === 0 && result && !plan && (
            <span className="px-1.5 text-xs text-muted-foreground tabular-nums">
              {tr("tabs.columnscountRowscount", { columnsCount: result.columns.length, rowsCount: `${formatCount(result.rows.length)}${result.hasMore ? "+" : ""}` })}</span>
          )}
          {count === 1 && result && (plan || pinned.length > 0) && (
            <button
              onClick={() => setActiveResult(tab.id, 0)}
              className={cn(
                "flex h-5 shrink-0 items-center gap-1 rounded-[5px] px-2 text-xs text-muted-foreground hover:bg-hover hover:text-foreground",
                !plan && !pin && "bg-active text-foreground",
              )}
            >
              {resultLabel(result, 0)}
            </button>
          )}
          {count > 1 && results.map((r, i) => (
            <button
              key={i}
              onClick={() => setActiveResult(tab.id, i)}
              className={cn(
                "flex h-5 shrink-0 items-center gap-1 rounded-[5px] px-2 text-xs text-muted-foreground hover:bg-hover hover:text-foreground",
                !plan && !showError && !pin && i === index && "bg-active text-foreground",
              )}
              title={r.isQuery ? tr("tabs.columnscountRowscount", { columnsCount: r.columns.length, rowsCount: formatCount(r.rows.length) }) : undefined}
            >
              {resultLabel(r, i)}
              {r.isQuery && (
                <span className="text-[10.5px] text-faint-foreground tabular-nums">
                  {formatCount(r.rows.length)}
                  {r.hasMore ? "+" : ""}
                </span>
              )}
            </button>
          ))}
          {error && (count > 1 || pinned.length > 0) && (
            <button
              onClick={() => setActiveResult(tab.id, results.length)}
              className={cn(
                "flex h-5 shrink-0 items-center gap-1 rounded-[5px] px-2 text-xs hover:bg-hover",
                error.cancelled ? "text-muted-foreground" : "text-destructive",
                !plan && showError && "bg-active",
              )}
            >
              {error.cancelled ? <CircleStop className="size-3" /> : <AlertTriangle className="size-3" />}
              {error.cancelled ? tr("layout.stopped") : tr("tabs.error")}
            </button>
          )}
          {(result?.isQuery || pin) && !plan && (
            <span className="sticky right-0 ml-auto flex shrink-0 items-center gap-0.5 bg-background">
              {pinNotice && <span className="px-1 text-xs text-destructive">{pinNotice}</span>}
              <ChartToggle show={chart.show} onChange={(show) => setChart({ ...chart, show })} />
              {pin ? (
                <Button
                  variant="ghost"
                  size="sm"
                  className="h-5 px-1.5 text-xs"
                  title={tr("tabs.unpinMiddleClickTab")}
                  onClick={() => unpinResult(tab.id, pin.id)}
                >
                  <PinOff />
                  {tr("tabs.unpin")}</Button>
              ) : (
                <Button
                  variant="ghost"
                  size="sm"
                  className="h-5 px-1.5 text-xs"
                  title={tr("tabs.pinResultNextRunOpens")}
                  onClick={() => {
                    const why = pinResult(tab.id, index);
                    const pinned = useTabs.getState().tabs.find((t) => t.id === tab.id);
                    if (!why && pinned?.kind === "query" && pinned.pinnedActive) movePinnedChart(tab.id, index, pinned.pinnedActive);
                    setPinNotice(why);
                    if (why) setTimeout(() => setPinNotice(null), 4000);
                  }}
                >
                  <Pin />
                  {tr("tabs.pin")}</Button>
              )}
              <Button
                variant="ghost"
                size="sm"
                className="h-5 px-1.5 text-xs"
                title={tr("tabs.compareAnotherResultSameAnother")}
                onClick={() => useResultCompare.getState().open(pin ? { tabId: tab.id, pin: pin.id } : { tabId: tab.id, index })}
              >
                <Diff />
                {tr("tabs.compare")}</Button>
              {result?.isQuery && (
                <Button
                  variant="ghost"
                  size="sm"
                  className="h-5 px-1.5 text-xs"
                  disabled={!exportAll}
                  title={exportAll ? tr("tabs.runQueryAgainExportAll") : tr("tabs.resultCameStatementReturnedSeveral")}
                  onClick={exportAll}
                >
                  <Download />
                  {tr("sidebar.export")}</Button>
              )}
            </span>
          )}
        </div>
      )}
      {!plan && !pin && re && !chartOn && <ResultEditBar tab={tab} index={index} edit={re} />}
      {!plan && (
        <SaveErrorBanner
          err={tab.saveError}
          onLocate={
            tab.saveError?.ref && tab.saveError.result === index && tab.saveError.source !== null
              ? () => tabActions(tab.id)?.table?.locate(tab.saveError!.ref!, tab.saveError!.source!)
              : undefined
          }
          onDismiss={() => useTabs.getState().patchTab(tab.id, { saveError: null })}
        />
      )}
      {!plan && txOpen(tab) && tab.tx?.status === "active" && tab.saved && !tab.saved.committed && !tab.saveError && (
        <Banner tone="warning" icon={<GitCommitHorizontal />}>
          <span>
            <b className="font-semibold">{tr("layout.transaction")}</b>{trx("tabs.savedChangesArentCommittedYet", { txCommit: <span className="opacity-70">{SHORTCUT_LABELS.tx_commit}</span>, txRollback: <span className="opacity-70">{SHORTCUT_LABELS.tx_rollback}</span> })}</span>
        </Banner>
      )}
      <div className="relative min-h-0 flex-1">{body}</div>
    </div>
  );
}

/** The "执行计划" entry of the results strip. */
export function PlanTabButton({
  active,
  running,
  failed,
  onClick,
}: {
  active: boolean;
  running: boolean;
  failed: boolean;
  onClick: () => void;
}) {
  return (
    <button
      onClick={onClick}
      className={cn(
        "flex h-5 shrink-0 items-center gap-1 rounded-[5px] px-2 text-xs text-muted-foreground hover:bg-hover hover:text-foreground",
        active && "bg-active text-foreground",
        failed && "text-destructive",
      )}
    >
      {running ? <Loader2 className="size-3 animate-spin" /> : failed ? <AlertTriangle className="size-3" /> : <ListTree className="size-3" />}
      {tr("tabs.explain")}</button>
  );
}

/**
 * Above an editable query result: what can be edited (or the one-line reason it cannot),
 * and the edit actions. Pending edits of every result are saved together.
 */
function ResultEditBar({ tab, index, edit }: { tab: QueryTab; index: number; edit: ResultEdit }) {
  const { saveEdits, previewEdits, discardEdits, undoEdit, redoEdit } = useTabs.getState();
  const result = tab.results[index];
  const model = useMemo(() => (edit.info && result ? resultModel(edit.info, result) : null), [edit.info, result]);
  const total = tab.resultEdits.reduce((n, r) => n + (r ? editsCount(r.edits) : 0), 0);
  const here = editsCount(edit.edits);
  const busy = tab.running || tab.txBusy || tab.saving || !!tab.loadingMore;
  // Read elsewhere than where the connection leads now. Saving takes every result's edits along.
  const now = useConnections((s) => s.places[tab.connId]);
  const why = (i: number) => {
    const r = tab.results[i];
    return r && resultMoved(tab, r.place, now) ? movedWhy(r.place, tab.connId) : null;
  };
  const blocked = why(index) ?? tab.resultEdits.map((r, i) => (r && editsCount(r.edits) > 0 ? why(i) : null)).find(Boolean) ?? null;

  let left: React.ReactNode;
  if (edit.infoError) {
    left = (
      <span className="flex min-w-0 items-center gap-1 text-muted-foreground" title={edit.infoError}>
        <Lock className="size-3 shrink-0" />
        <span className="truncate">{tr("tabs.readOnlyCouldntConfirmWhere", { infoError: edit.infoError })}</span>
      </span>
    );
  } else if (!model) {
    left = (
      <span className="flex items-center gap-1 text-faint-foreground">
        <Loader2 className="size-3 animate-spin" /> {tr("tabs.checkingWhichColumnsEdited")}</span>
    );
  } else if (model.readOnly) {
    const hints = model.sources.map((s) => s.readOnly).filter(Boolean) as string[];
    left = (
      <span className="flex min-w-0 items-center gap-1 text-muted-foreground" title={hints.join("\n") || model.readOnly}>
        <Lock className="size-3 shrink-0" />
        <span className="truncate">{tr("tabs.readOnly", { readOnly: model.readOnly })}</span>
      </span>
    );
  } else {
    const editable = model.sources.filter((s) => !s.readOnly).map((s) => s.table.name);
    const readOnly = model.sources.filter((s) => s.readOnly);
    left = (
      <span className="flex min-w-0 items-center gap-1 text-muted-foreground">
        <PencilLine className="size-3 shrink-0 text-primary" />
        <span className="truncate" title={readOnly.map((s) => tr("tabs.nameColonReadOnly", { name: s.table.name, readOnly: s.readOnly })).join("\n") || undefined}>
          {tr("tabs.editable", { editable: editable.join(tr("tabs.listSep")) })}
          {readOnly.length > 0 && <span className="text-faint-foreground"> · {readOnly.map((s) => s.table.name).join(tr("tabs.listSep"))} {tr("tabs.readOnlyInline")}</span>}
          {!model.rowSource && model.sources.length > 1 && <span className="text-faint-foreground"> {tr("tabs.resultsSeveralTablesOnlyCells")}</span>}
        </span>
      </span>
    );
  }
  const canEdit = !!model && !model.readOnly;
  return (
    <div className="flex h-8 shrink-0 items-center gap-1 border-b border-border px-2 text-xs">
      {left}
      {(canEdit || total > 0) && (
        <div className="ml-auto flex shrink-0 items-center gap-1">
          {model?.rowSource !== null && canEdit && (
            <Button
              variant="ghost"
              size="sm"
              blocked={why(index)}
              disabled={busy}
              onClick={() => tabActions(tab.id)?.table?.command("add_row")}
              title={tr("tabs.addRowEmptyColumnsGet", { add_row: SHORTCUT_LABELS.add_row })}
            >
              <Plus />
              {tr("palette.addRow")}</Button>
          )}
          {total > here && <span className="text-faint-foreground">{tr("tabs.otherResults", { total: total - here })}</span>}
          <EditActions
            busy={busy}
            saving={tab.saving}
            count={total}
            canUndo={edit.undo.length > 0}
            canRedo={edit.redo.length > 0}
            manual={tab.commitMode === "manual"}
            onUndo={() => undoEdit(tab.id)}
            onRedo={() => redoEdit(tab.id)}
            onPreview={() => void previewEdits(tab.id)}
            onDiscard={() => discardEdits(tab.id)}
            onSave={() => void saveEdits(tab.id)}
            blocked={blocked}
          />
        </div>
      )}
    </div>
  );
}
