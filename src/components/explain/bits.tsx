// Small pieces shared by the plan views: heat bars, row counts, issue icons, table / index links.
import { CircleAlert, Info, KeyRound, OctagonAlert, Table2, TriangleAlert } from "lucide-react";

import {
  compactRows,
  estimateRatio,
  exactRows,
  heatLevel,
  type Issue,
  misestimated,
  type NodeKind,
  type PlanNode,
  ratioText,
  type Severity,
} from "@/lib/explain";
import { cn } from "@/lib/utils";
import { tr } from "@/i18n";

export const HEAT_BG = ["bg-transparent", "bg-heat-1", "bg-heat-2", "bg-heat-3", "bg-heat-4"] as const;
export const HEAT_TEXT = ["", "text-heat-1", "text-heat-2", "text-heat-3", "text-heat-4"] as const;

/** Share of the statement in this node alone: a bar and the percentage. */
export function HeatBar({ share, className }: { share: number | null; className?: string }) {
  const level = heatLevel(share);
  return (
    <span className={cn("relative inline-block h-[5px] w-9 shrink-0 overflow-hidden rounded-full bg-muted", className)}>
      {share !== null && share > 0 && (
        <span
          className={cn("absolute inset-y-0 left-0 rounded-full", level === 0 ? "bg-faint-foreground/50" : HEAT_BG[level])}
          style={{ width: `${Math.max(3, Math.round(share * 100))}%` }}
        />
      )}
    </span>
  );
}

export function percent(share: number | null): string {
  if (share === null) return "";
  if (share > 0 && share < 0.01) return "<1%";
  return `${Math.round(share * 100)}%`;
}

/** Why the rows cell is highlighted. */
export function misestimateTitle(n: PlanNode): string | undefined {
  const r = estimateRatio(n);
  if (r === null || !misestimated(n)) return undefined;
  return tr("explain.actualRowsThanEstimatedBig", { r: ratioText(r) });
}

/** `估算 → 实际` rows per loop, highlighted when they differ 10× or more. */
export function RowsCell({ n, analyze }: { n: PlanNode; analyze: boolean }) {
  if (n.neverExecuted) return <span className="text-faint-foreground">{tr("conn.notRun")}</span>;
  const bad = misestimated(n);
  const est = n.estRows !== null ? compactRows(n.estRows) : "–";
  if (!analyze || n.actRows === null) return <span title={n.estRows !== null ? tr("explain.estEstrows", { estRows: exactRows(n.estRows) }) : undefined}>{est}</span>;
  return (
    <span
      className={cn("inline-flex items-center gap-1 rounded-[3px] px-1", bad && "bg-destructive/12 font-medium text-destructive")}
      title={misestimateTitle(n) ?? tr("explain.estRowsActualRowsPer", { estRows: n.estRows !== null ? exactRows(n.estRows) : "–", actRows: exactRows(n.actRows) })}
    >
      <span className={cn(!bad && "text-faint-foreground")}>{est}</span>
      <span className={cn(!bad && "text-faint-foreground")}>→</span>
      <span>{compactRows(n.actRows)}</span>
    </span>
  );
}

const SEVERITY_ORDER: Record<Severity, number> = { critical: 0, warning: 1, info: 2 };

export function worst(issues: Issue[] | undefined): Severity | null {
  if (!issues?.length) return null;
  return issues.reduce((a, b) => (SEVERITY_ORDER[b.severity] < SEVERITY_ORDER[a.severity] ? b : a)).severity;
}

export function SeverityIcon({ severity, className }: { severity: Severity; className?: string }) {
  if (severity === "critical") return <OctagonAlert className={cn("size-3.5 shrink-0 text-destructive", className)} />;
  if (severity === "warning") return <TriangleAlert className={cn("size-3.5 shrink-0 text-warning", className)} />;
  return <Info className={cn("size-3.5 shrink-0 text-primary", className)} />;
}

export const SEVERITY_LABEL: Record<Severity, string> = { get critical() { return tr("explain.critical"); }, get warning() { return tr("explain.warning"); }, get info() { return tr("explain.info"); } };

/** Color of a node's kind marker. */
export function kindTone(kind: NodeKind): string {
  switch (kind) {
    case "fullScan":
      return "bg-destructive";
    case "fullIndexScan":
      return "bg-warning";
    case "indexScan":
    case "indexOnlyScan":
      return "bg-success";
    case "otherScan":
      return "bg-faint-foreground";
    case "join":
      return "bg-primary";
    case "sort":
    case "aggregate":
    case "hash":
    case "materialize":
      return "bg-[#a855f7]";
    case "modify":
      return "bg-heat-2";
    default:
      return "bg-border-strong";
  }
}

export function KindDot({ kind }: { kind: NodeKind }) {
  return <span className={cn("inline-block size-[7px] shrink-0 rounded-full", kindTone(kind))} />;
}

/** A table name that shows the table in the sidebar. */
export function TableLink({
  name,
  alias,
  title,
  onClick,
  className,
}: {
  name: string;
  alias?: string | null;
  /** Full name (with the schema) for the tooltip. */
  title?: string | null;
  onClick?: () => void;
  className?: string;
}) {
  return (
    <button
      type="button"
      onClick={(e) => {
        e.stopPropagation();
        onClick?.();
      }}
      disabled={!onClick}
      title={`${title ?? name}${onClick ? tr("explain.findTableSidebar") : ""}`}
      className={cn(
        "inline-flex min-w-0 shrink items-center gap-0.5 rounded-[3px] font-mono text-[11px] text-foreground/90 enabled:hover:bg-selection enabled:hover:text-primary",
        className,
      )}
    >
      <Table2 className="size-3 shrink-0 text-faint-foreground" />
      <span className="truncate">
        {name}
        {alias && alias !== name ? <span className="text-faint-foreground"> {alias}</span> : null}
      </span>
    </button>
  );
}

/** An index name that opens the table's designer on it. */
export function IndexLink({ name, onClick, className }: { name: string; onClick?: () => void; className?: string }) {
  return (
    <button
      type="button"
      onClick={(e) => {
        e.stopPropagation();
        onClick?.();
      }}
      disabled={!onClick}
      title={onClick ? tr("explain.seeIndexTableDesigner") : undefined}
      className={cn(
        "inline-flex min-w-0 shrink items-center gap-0.5 rounded-[3px] font-mono text-[11px] text-success enabled:hover:bg-selection enabled:hover:text-primary",
        className,
      )}
    >
      <KeyRound className="size-3 shrink-0" />
      <span className="truncate">{name}</span>
    </button>
  );
}

/** Rows (documents) a plan returned or is estimated to return, counted. */
export function returnedText(n: number, docs: boolean): string {
  const rows = exactRows(Math.round(n));
  return docs ? tr("explain.docsCount", { rows }) : tr("explain.compactrows", { rows });
}

/** Short chips after a node's name: rows the filter dropped, spills, batches. */
export function nodeChips(n: PlanNode): { text: string; tone: "warn" | "muted"; title?: string }[] {
  const out: { text: string; tone: "warn" | "muted"; title?: string }[] = [];
  if (n.removedRows !== null && n.removedRows > 0) {
    const key = n.docsExamined !== null ? "explain.filteredOutDocs" : "explain.filteredOutRows";
    out.push({ text: tr(key, { removedRows: compactRows(n.removedRows) }), tone: "muted", title: n.filter ?? undefined });
  }
  if (n.spill) out.push({ text: tr("explain.spilledDisk"), tone: "warn", title: n.spill });
  if (n.batches !== null && n.batches > 1) out.push({ text: tr("explain.batches", { batches: exactRows(n.batches) }), tone: "warn", title: tr("explain.hashTableDidntFitMemory") });
  if (n.filesort) out.push({ text: "filesort", tone: "muted", title: tr("explain.usingFilesortExtraSort") });
  if (n.tempTable) out.push({ text: tr("explain.tempTable"), tone: "muted", title: tr("explain.usedTemporaryTable") });
  if (n.workersLaunched !== null) {
    out.push({ text: tr("explain.parallelWorkers", { workersLaunched: exactRows(n.workersLaunched), workers: exactRows(n.workersPlanned ?? n.workersLaunched) }), tone: "muted" });
  } else if (n.workersPlanned !== null) {
    out.push({ text: tr("explain.workersplannedParallel", { workersPlanned: exactRows(n.workersPlanned) }), tone: "muted" });
  }
  return out;
}

export function Chip({ text, tone, title }: { text: string; tone: "warn" | "muted"; title?: string }) {
  return (
    <span
      title={title}
      className={cn(
        "shrink-0 rounded-[3px] px-1 text-[10.5px] leading-4",
        tone === "warn" ? "bg-warning/15 text-warning" : "bg-muted text-muted-foreground",
      )}
    >
      {text}
    </span>
  );
}

export function EmptyNote({ children }: { children: React.ReactNode }) {
  return (
    <div className="flex h-full items-center justify-center gap-1.5 p-6 text-xs text-faint-foreground">
      <CircleAlert className="size-3.5" />
      {children}
    </div>
  );
}
