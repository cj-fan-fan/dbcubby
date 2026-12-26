// The execution plan below a query tab's editor: a summary on top, the plan as a tree (default),
// a graph or the database's own output, and on the side the problems found or the selected
// node's details. A plan can be pinned and compared with the next one.
import {
  ArrowLeft,
  CircleCheck,
  FileText,
  GitCompareArrows,
  Info,
  ListTree,
  Loader2,
  Network,
  Pin,
  PinOff,
  Play,
  RefreshCw,
  TriangleAlert,
  Undo2,
  Wand2,
} from "lucide-react";
import { lazy, Suspense, useCallback, useMemo, useState } from "react";
import { Group, Panel, Separator } from "react-resizable-panels";

import { ErrorPanel } from "@/components/tabs/ErrorPanel";
import { Button } from "@/components/ui/button";
import {
  EMPTY_EXPLAIN,
  exactRows,
  type ExplainMode,
  initialCollapsed,
  type Issue,
  type Plan,
  type PlanNode,
  planCost,
  planMs,
  type PlanView,
  savepointNote,
  txSincePlan,
} from "@/lib/explain";
import { lineCol } from "@/lib/sql";
import type { DbKind } from "@/lib/types";
import { cn, formatTime } from "@/lib/utils";
import type { MongoTab, QueryTab } from "@/stores/tabs";

import { returnedText, SeverityIcon } from "./bits";
import { CompareView } from "./CompareView";
import { NodeDetails } from "./NodeDetails";
import { PlanTree, type NodeLinks } from "./PlanTree";
import { PlanTableView, RawView } from "./RawView";
import { canDesign, copyText, openIndexDesigner, patchExplain, refetch, revealTable, savePlan, suggestIndex } from "./run";
import { tr } from "@/i18n";

const PlanGraph = lazy(() => import("./PlanGraph").then((m) => ({ default: m.PlanGraph })));

const NO_SET: ReadonlySet<number> = new Set();

const DB_NAME: Partial<Record<Plan["kind"], string>> = { postgres: "PostgreSQL", mysql: "MySQL", sqlite: "SQLite", mongodb: "MongoDB" };

/** Refusals ran nothing, so "执行出错" would be wrong. */
const REFUSED = new Set(["EXPLAIN_NON_TRANSACTIONAL", "EXPLAIN_WRITES", "TX_FAILED"]);

function errorTitle(code: string | null | undefined): string {
  if (code === "EXPLAIN_TIMEOUT") return tr("explain.timeLimitExceeded");
  return code && REFUSED.has(code) ? tr("explain.didntRun") : tr("explain.couldntGetQueryPlan");
}

export function PlanPanel({
  tab,
  kind,
  onExplain,
  onLocateError,
}: {
  tab: QueryTab | MongoTab;
  kind: DbKind;
  onExplain: (mode: ExplainMode) => void;
  onLocateError: (offset: number) => void;
}) {
  const ex = tab.explain ?? EMPTY_EXPLAIN;
  const run = ex.current;
  const plan = run?.plan ?? null;
  const text = tab.kind === "query" ? tab.sql : tab.text;

  // Collapsed nodes, per plan: big plans start folded below a few levels.
  const [folds, setFolds] = useState<{ key: string | null; set: ReadonlySet<number> }>({ key: null, set: NO_SET });
  const collapsed = run && folds.key === run.key ? folds.set : run ? initialCollapsed(run.plan) : NO_SET;
  const setCollapsed = useCallback(
    (fn: (prev: ReadonlySet<number>) => ReadonlySet<number>) =>
      setFolds((f) => {
        const key = tab.explain?.current?.key ?? null;
        const base = f.key === key ? f.set : tab.explain?.current ? initialCollapsed(tab.explain.current.plan) : NO_SET;
        return { key, set: fn(base) };
      }),
    [tab.explain],
  );

  const select = useCallback((id: number | null) => patchExplain(tab.id, { selected: id }), [tab.id]);
  const setView = (view: PlanView) => patchExplain(tab.id, { view });

  const designable = canDesign(tab);
  const links: NodeLinks = useMemo(
    () => ({
      table: (n) => n.relation && void revealTable(tab.id, kind, n.relation, n.schema),
      index: designable
        ? (n) => n.relation && n.index && void openIndexDesigner(tab.id, kind, { name: n.relation, schema: n.schema }, { focus: n.index })
        : undefined,
    }),
    [tab.id, kind, designable],
  );
  const onDesign = designable
    ? (n: PlanNode) => n.relation && void openIndexDesigner(tab.id, kind, { name: n.relation, schema: n.schema }, {})
    : undefined;

  if (ex.error && !ex.running) {
    const offset = ex.error.docOffset;
    return (
      <div className="relative h-full">
        <ErrorPanel
          error={ex.error}
          title={errorTitle(ex.error.code)}
          location={offset !== undefined ? lineCol(text, offset) : null}
          onLocate={offset !== undefined ? () => onLocateError(offset) : undefined}
        />
        {run && (
          <div className="absolute inset-x-0 bottom-3 flex justify-center">
            <Button variant="secondary" size="sm" className="rounded-full px-3 shadow-popover" onClick={() => patchExplain(tab.id, { error: null })}>
              <ArrowLeft />
              {tr("explain.backPreviousPlan", { at: formatTime(run.at) })}</Button>
          </div>
        )}
      </div>
    );
  }

  if (!plan) {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-1.5 text-xs text-muted-foreground">
        {ex.running ? (
          <>
            <Loader2 className="size-4 animate-spin" />
            {ex.running === "analyze" ? tr("explain.runningMeasuringRealStopToolbar") : tr("explain.gettingQueryPlan")}
          </>
        ) : (
          tr("explain.queryPlanAppearsHere")
        )}
      </div>
    );
  }

  const pinned = ex.pinned;
  const canCompare = !!pinned && pinned.key !== run!.key;
  const view: PlanView = ex.view === "compare" && !canCompare ? "tree" : ex.view === "graph" && plan.nodes.length === 0 ? "tree" : ex.view;
  const selectedNode = ex.selected !== null ? (plan.nodes[ex.selected] ?? null) : null;
  const sideBySide = view === "tree" || view === "graph";

  const main =
    view === "compare" && canCompare ? (
      <CompareView before={pinned!} after={run!} onUnpin={() => patchExplain(tab.id, { pinned: null, view: "tree" })} />
    ) : view === "raw" ? (
      <RawView plan={plan} onCopy={copyText} onSave={() => savePlan(plan, run!.at)} />
    ) : plan.nodes.length === 0 && plan.table ? (
      <div className="h-full overflow-auto">
        <div className="border-b border-border px-3 py-1.5 text-[11px] text-muted-foreground">
          {tr("explain.serverOnlyGivesEXPLAINTable")}</div>
        <PlanTableView table={plan.table} />
      </div>
    ) : view === "graph" ? (
      <Suspense fallback={<div className="flex h-full items-center justify-center text-xs text-faint-foreground">{tr("explain.loadingGraph")}</div>}>
        <PlanGraph plan={plan} selected={ex.selected} onSelect={select} />
      </Suspense>
    ) : (
      <PlanTree plan={plan} selected={ex.selected} onSelect={select} collapsed={collapsed} setCollapsed={setCollapsed} links={links} />
    );

  return (
    <div className="flex h-full min-h-0 flex-col">
      <Toolbar
        plan={plan}
        at={run!.at}
        view={view}
        setView={setView}
        canCompare={canCompare}
        pinned={!!pinned && pinned.key === run!.key}
        hasPinned={!!pinned}
        running={ex.running}
        onPin={() => patchExplain(tab.id, pinned?.key === run!.key ? { pinned: null } : { pinned: run })}
        onRefetch={(mode) => void refetch(tab.id, mode)}
        onExplainCursor={onExplain}
      />
      <Summary plan={plan} />
      <Banners plan={plan} at={run!.at} tab={tab} />
      <div className="min-h-0 flex-1">
        {sideBySide ? (
          <Group orientation="horizontal" className="h-full">
            <Panel minSize={240}>{main}</Panel>
            <Separator className="resize-handle" />
            <Panel defaultSize="26%" minSize={220} maxSize="60%">
              {selectedNode ? (
                <div className="flex h-full flex-col border-l border-border">
                  <button
                    onClick={() => select(null)}
                    className="flex h-6 shrink-0 items-center gap-1 border-b border-border px-2 text-[11px] text-muted-foreground hover:bg-hover hover:text-foreground"
                  >
                    <ArrowLeft className="size-3" />
                    {plan.issues.length > 0 ? tr("explain.allIssues", { issuesCount: plan.issues.length }) : tr("explain.overview")}
                  </button>
                  <div className="min-h-0 flex-1">
                    <NodeDetails plan={plan} node={selectedNode} onClose={() => select(null)} links={links} onDesign={onDesign} onCopy={(t) => void copyText(t)} />
                  </div>
                </div>
              ) : (
                <Inspector plan={plan} onSelect={select} onIndex={(i) => i.index && suggestIndex(tab.id, kind, i.index)} designable={designable} />
              )}
            </Panel>
          </Group>
        ) : (
          main
        )}
      </div>
    </div>
  );
}

function Toolbar({
  plan,
  at,
  view,
  setView,
  canCompare,
  pinned,
  hasPinned,
  running,
  onPin,
  onRefetch,
  onExplainCursor,
}: {
  plan: Plan;
  at: number;
  view: PlanView;
  setView: (v: PlanView) => void;
  canCompare: boolean;
  pinned: boolean;
  hasPinned: boolean;
  running: ExplainMode | null;
  onPin: () => void;
  onRefetch: (mode: ExplainMode) => void;
  onExplainCursor: (mode: ExplainMode) => void;
}) {
  const analyze = plan.mode === "analyze";
  const views: { id: PlanView; label: string; icon: React.ReactNode; show: boolean; title?: string }[] = [
    { id: "tree", label: tr("explain.tree"), icon: <ListTree />, show: true },
    { id: "graph", label: tr("explain.graph"), icon: <Network />, show: plan.nodes.length > 0 },
    { id: "raw", label: tr("explain.raw"), icon: <FileText />, show: true, title: tr("explain.databasesRawOutputCopySave") },
    { id: "compare", label: tr("explain.compare"), icon: <GitCompareArrows />, show: canCompare, title: tr("explain.comparePinnedPlan") },
  ];
  return (
    <div className="flex h-8 shrink-0 items-center gap-1.5 border-b border-border px-2">
      <div role="tablist" className="flex h-6 items-center gap-px rounded-md bg-muted p-[2px]">
        {views
          .filter((v) => v.show)
          .map((v) => (
            <button
              key={v.id}
              role="tab"
              aria-selected={view === v.id}
              title={v.title}
              onClick={() => setView(v.id)}
              className={cn(
                "flex h-[20px] items-center gap-1 rounded-[4px] px-2 text-xs whitespace-nowrap text-muted-foreground [&_svg]:size-3",
                view === v.id ? "bg-background text-foreground shadow-[0_0.5px_2px_rgba(0,0,0,0.15)]" : "hover:text-foreground",
              )}
            >
              {v.icon}
              {v.label}
            </button>
          ))}
      </div>
      <span
        className={cn("rounded-[3px] border px-1 text-[10.5px] leading-4", analyze ? "border-warning/50 text-warning" : "border-primary/40 text-primary")}
        title={analyze ? tr("explain.statementReallyRanNumbersWere") : tr("explain.databasesEstimateStatementDidntRun")}
      >
        {analyze ? (plan.kind === "mongodb" ? "executionStats" : tr("explain.analyzed")) : plan.kind === "mongodb" ? "queryPlanner" : tr("explain.estimated")}
      </span>
      <span className="truncate text-[11px] text-faint-foreground" title={plan.serverVersion}>
        {formatTime(at)}
        {plan.stopped ? tr("explain.interrupted") : ""}
      </span>
      {running && (
        <span className="flex items-center gap-1 text-[11px] text-muted-foreground">
          <Loader2 className="size-3 animate-spin" />
          {running === "analyze" ? tr("explain.runningReal") : tr("explain.getting")}
        </span>
      )}
      <div className="ml-auto flex items-center gap-0.5">
        <Button
          variant="ghost"
          size="sm"
          onClick={onPin}
          title={pinned ? tr("explain.unpin") : hasPinned ? tr("explain.pinPlanInsteadReplacesOne") : tr("explain.pinPlanChangeIndexesStatement")}
          className={cn(pinned && "text-primary")}
        >
          {pinned ? <PinOff /> : <Pin />}
          {pinned ? tr("explain.pinnedLabel") : tr("explain.pin")}
        </Button>
        <Button variant="ghost" size="sm" disabled={!!running} onClick={() => onRefetch(plan.mode)} title={tr("explain.getPlanSameStatementAgain")}>
          <RefreshCw />
          {tr("explain.getAgain")}</Button>
        {!analyze && (
          <Button variant="ghost" size="sm" disabled={!!running} onClick={() => onRefetch("analyze")} title={tr("explain.runSameStatementOnceReal")}>
            <Play />
            {tr("tabs.analyze")}</Button>
        )}
        <Button
          variant="ghost"
          size="icon-sm"
          disabled={!!running}
          onClick={() => onExplainCursor(plan.mode)}
          title={tr("explain.seePlanStatementCursor")}
          className="text-muted-foreground"
        >
          <Wand2 />
        </Button>
      </div>
    </div>
  );
}

function Summary({ plan }: { plan: Plan }) {
  const s = plan.summary;
  const mongo = plan.kind === "mongodb";
  const items: { label: string; value: string; tone?: "good" | "warn"; title?: string }[] = [];
  if (s.totalMs !== null) items.push({ label: tr("explain.totalTime"), value: planMs(s.totalMs), title: tr("explain.timeStatementRanWithoutNetwork") });
  if (s.planningMs !== null) items.push({ label: tr("explain.planning"), value: planMs(s.planningMs), title: tr("explain.timeDatabaseSpentChoosingHow") });
  if (s.totalCost !== null) items.push({ label: tr("explain.cost"), value: planCost(s.totalCost), title: tr("explain.databasesEstimatedTotalCostComparing") });
  if (mongo) {
    if (s.docsExamined !== null) items.push({ label: tr("explain.docsExaminedHeader"), value: exactRows(s.docsExamined) });
    if (s.keysExamined !== null) items.push({ label: tr("explain.keysExamined"), value: exactRows(s.keysExamined) });
  } else if (s.rowsRead !== null) {
    items.push({
      label: s.rowsReadEstimated ? tr("explain.estimatedReads") : tr("explain.reads"),
      value: tr("explain.compactrows", { rows: exactRows(Math.round(s.rowsRead)) }),
      title: tr("explain.rowsReadTablesAllScan"),
    });
  }
  if (s.rowsOut !== null && !plan.executed?.writes) {
    items.push({ label: plan.mode === "analyze" ? tr("explain.returned") : tr("explain.estimatedReturned"), value: returnedText(s.rowsOut, mongo) });
  }
  if (s.indexes.length > 0) {
    items.push({ label: tr("explain.indexesUsed"), value: s.indexes.join(tr("common.listSep")), tone: "good" });
  } else if (plan.nodes.length > 0) {
    items.push({ label: tr("design.indexes"), value: tr("explain.noIndexUsed"), tone: s.fullScans.length > 0 ? "warn" : undefined });
  }
  if (s.fullScans.length > 0) items.push({ label: tr("explain.fullTableScans"), value: s.fullScans.join(tr("common.listSep")), tone: "warn" });
  if (s.jit) items.push({ label: "JIT", value: s.jit });
  for (const t of s.triggers) items.push({ label: tr("explain.trigger", { key: t.key }), value: t.value });

  return (
    <div className="flex shrink-0 flex-wrap items-baseline gap-x-5 gap-y-1 border-b border-border px-3 py-1.5">
      {items.map((it, i) => (
        <div key={i} className="flex min-w-0 items-baseline gap-1.5" title={it.title}>
          <span className="shrink-0 text-[10.5px] text-muted-foreground">{it.label}</span>
          <span
            className={cn(
              "max-w-[320px] truncate text-[13px] font-semibold tabular-nums",
              it.tone === "good" && "text-success",
              it.tone === "warn" && "text-warning",
            )}
          >
            {it.value}
          </span>
        </div>
      ))}
      {s.settings.length > 0 && (
        <div className="flex min-w-0 items-baseline gap-1.5" title={s.settings.map((p) => `${p.key} = ${p.value}`).join("\n")}>
          <span className="shrink-0 text-[10.5px] text-muted-foreground">{tr("explain.changedSettings")}</span>
          <span className="max-w-[320px] truncate font-mono text-[11px]">{s.settings.map((p) => `${p.key}=${p.value}`).join(" ")}</span>
        </div>
      )}
    </div>
  );
}

/** What the measured run did to the data (always undone), and runs that were cut short. */
function Banners({ plan, at, tab }: { plan: Plan; at: number; tab: QueryTab | MongoTab }) {
  const e = plan.executed;
  // The transaction may have been committed or rolled back since the plan was taken.
  const since = e?.inUserTx
    ? txSincePlan(at, tab.kind === "query" ? tab.tx : null, tab.kind === "query" && tab.txNotice ? tab.txNotice : null)
    : "open";
  const out: React.ReactNode[] = [];
  if (plan.stopped) {
    out.push(
      <div key="stopped" className="flex items-center gap-1.5 border-b border-border bg-warning/10 px-3 py-1 text-xs">
        <TriangleAlert className="size-3.5 shrink-0 text-warning" />
        {plan.notes[0] ?? tr("explain.runWasInterruptedActualNumbers")}
      </div>,
    );
  }
  if (e?.writes && e.rolledBack) {
    out.push(
      <div key="rb" className="flex items-center gap-1.5 border-b border-border bg-success/10 px-3 py-1 text-xs" role="status">
        <Undo2 className="size-3.5 shrink-0 text-success" />
        <span className="font-semibold text-success">{tr("explain.rolledBackDataDidntChange")}</span>
        <span className="truncate text-muted-foreground">
          {e.affected !== null ? tr("explain.runChangedRows", { affected: exactRows(e.affected) }) : ""}
          {e.inUserTx ? savepointNote(true, since) : tr("explain.statementRanOwnTransactionRolled")}
        </span>
      </div>,
    );
  } else if (e && !e.writes && e.inUserTx) {
    out.push(
      <div key="tx" className="flex items-center gap-1.5 border-b border-border px-3 py-1 text-xs text-muted-foreground">
        <Info className="size-3.5 shrink-0" />
        {savepointNote(false, since)}
      </div>,
    );
  }
  return out.length > 0 ? <>{out}</> : null;
}

/** The problems found and the notes, when no node is selected. */
function Inspector({
  plan,
  onSelect,
  onIndex,
  designable,
}: {
  plan: Plan;
  onSelect: (id: number) => void;
  onIndex: (i: Issue) => void;
  designable: boolean;
}) {
  const notes = plan.stopped ? plan.notes.slice(1) : plan.notes;
  return (
    <div className="h-full overflow-y-auto border-l border-border px-3 py-2 text-xs">
      {plan.issues.length === 0 ? (
        <div className="mb-3 flex items-center gap-1.5 text-success">
          <CircleCheck className="size-3.5" />
          {tr("explain.noObviousIssuesFound")}</div>
      ) : (
        <>
          <h4 className="mb-1.5 text-[10.5px] font-medium text-faint-foreground">{tr("explain.possibleIssuesFoundClickOne", { issuesCount: plan.issues.length })}</h4>
          {plan.issues.map((i, k) => (
            <IssueItem
              key={k}
              issue={i}
              onSelect={i.node !== null ? () => onSelect(i.node!) : undefined}
              onIndex={i.index && (i.index.statement || designable) ? () => onIndex(i) : undefined}
              mongo={plan.kind === "mongodb"}
            />
          ))}
        </>
      )}
      {notes.length > 0 && (
        <>
          <h4 className="mt-3 mb-1 text-[10.5px] font-medium text-faint-foreground">{tr("sidebar.notes")}</h4>
          {notes.map((n, k) => (
            <div key={k} className="mb-1 flex gap-1.5 text-muted-foreground">
              <Info className="mt-px size-3 shrink-0" />
              <span>{n}</span>
            </div>
          ))}
        </>
      )}
      {plan.serverVersion && (
        <div className="mt-3 text-[10.5px] text-faint-foreground">
          {/^\d/.test(plan.serverVersion) ? `${DB_NAME[plan.kind] ?? ""} ${plan.serverVersion}`.trim() : plan.serverVersion}
        </div>
      )}
    </div>
  );
}

function IssueItem({ issue: i, onSelect, onIndex, mongo }: { issue: Issue; onSelect?: () => void; onIndex?: () => void; mongo: boolean }) {
  return (
    <div
      role={onSelect ? "button" : undefined}
      onClick={onSelect}
      className={cn(
        "mb-1.5 rounded-md border px-2 py-1.5",
        i.severity === "critical" ? "border-destructive/30 bg-destructive/[0.05]" : i.severity === "warning" ? "border-warning/30 bg-warning/[0.06]" : "border-border",
        onSelect && "cursor-pointer hover:border-primary/50",
      )}
    >
      <div className="flex items-start gap-1.5">
        <SeverityIcon severity={i.severity} className="mt-px" />
        <span className="font-semibold">{i.title}</span>
      </div>
      <div className="mt-0.5 pl-5 text-muted-foreground">{i.detail}</div>
      {i.advice && <div className="mt-0.5 pl-5">{i.advice}</div>}
      {onIndex && (
        <div className="mt-1 pl-5">
          <Button
            size="sm"
            variant="secondary"
            onClick={(e) => {
              e.stopPropagation();
              onIndex();
            }}
            title={mongo ? tr("explain.putCreateIndexStatementEditorWont") : tr("explain.openIndexesPageTableDesigner")}
          >
            <Wand2 />
            {tr("explain.createIndex")}</Button>
        </div>
      )}
    </div>
  );
}
