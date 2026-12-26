// Everything known about one plan node: what it reads, rows and loops, time and cost, buffers,
// conditions, its problems and the database's own properties.
import { Copy, PencilRuler, X } from "lucide-react";
import { useMemo } from "react";

import { Button } from "@/components/ui/button";
import {
  estimateRatio,
  exactRows,
  issuesByNode,
  type Plan,
  type PlanNode,
  pages,
  planCost,
  planMs,
  ratioText,
  relationName,
  rowsOut,
  selfShare,
} from "@/lib/explain";
import { cn } from "@/lib/utils";

import { HeatBar, IndexLink, KindDot, misestimateTitle, percent, SEVERITY_LABEL, SeverityIcon, TableLink } from "./bits";
import type { NodeLinks } from "./PlanTree";
import { tr } from "@/i18n";

export function NodeDetails({
  plan,
  node: n,
  onClose,
  links,
  onDesign,
  onCopy,
}: {
  plan: Plan;
  node: PlanNode;
  onClose: () => void;
  links: NodeLinks;
  onDesign?: (n: PlanNode) => void;
  onCopy: (text: string) => void;
}) {
  const issues = useMemo(() => issuesByNode(plan).get(n.id) ?? [], [plan, n.id]);
  const analyze = plan.mode === "analyze";
  const share = selfShare(plan, n);
  const rel = relationName(n);
  const ratio = estimateRatio(n);
  const total = rowsOut(n);
  const parent = n.parent !== null ? plan.nodes[n.parent] : null;

  return (
    <div className="flex h-full min-w-0 flex-col bg-background">
      <div className="flex shrink-0 items-start gap-2 border-b border-border px-3 py-2">
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-1.5 text-[13px] font-semibold">
            <KindDot kind={n.kind} />
            <span className="truncate">{n.label}</span>
            {n.role && <span className="shrink-0 rounded-[3px] bg-muted px-1 text-[10.5px] font-normal text-muted-foreground">{n.role}</span>}
          </div>
          <div className="selectable mt-0.5 truncate font-mono text-[11px] text-muted-foreground" title={n.op}>
            {n.op}
            {n.detail ? ` · ${n.detail}` : ""}
          </div>
        </div>
        <Button variant="ghost" size="icon-sm" onClick={onClose} title={tr("explain.closeDetailsEsc")}>
          <X />
        </Button>
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto px-3 py-2 text-xs">
        {issues.length > 0 && (
          <Section title={tr("explain.issues")}>
            {issues.map((i, k) => (
              <div key={k} className="mb-1.5 flex gap-1.5">
                <SeverityIcon severity={i.severity} className="mt-px" />
                <div className="min-w-0">
                  <div className="font-medium">
                    <span className="sr-only">{tr("explain.severityLabel", { SEVERITY_LABEL: SEVERITY_LABEL[i.severity] })}</span>
                    {i.title}
                  </div>
                  <div className="text-muted-foreground">{i.detail}</div>
                </div>
              </div>
            ))}
          </Section>
        )}

        {(rel || n.index) && (
          <Section title={tr("explain.objectReadWritten")}>
            {rel && (
              <div className="flex min-w-0 items-center gap-1 py-0.5">
                <span className="shrink-0 text-muted-foreground">{plan.kind === "mongodb" ? tr("explain.collection") : tr("common.table")}</span>
                <TableLink name={rel} alias={n.alias} onClick={links.table ? () => links.table!(n) : undefined} />
                {onDesign && (
                  <Button variant="ghost" size="icon-sm" className="size-5" title={tr("explain.openTableDesigner")} onClick={() => onDesign(n)}>
                    <PencilRuler className="size-3" />
                  </Button>
                )}
              </div>
            )}
            {n.index && (
              <div className="flex min-w-0 items-center gap-1 py-0.5">
                <span className="shrink-0 text-muted-foreground">{tr("explain.index")}</span>
                <IndexLink name={n.index} onClick={links.index ? () => links.index!(n) : undefined} />
              </div>
            )}
            {n.tableRows !== null && <Line label={tr("explain.tableRows")}>{exactRows(n.tableRows)}</Line>}
          </Section>
        )}

        <Section title={tr("explain.rowsHeader")}>
          {n.neverExecuted && <div className="mb-1 text-warning">{tr("explain.nodeDidntRunConditionWasnt")}</div>}
          {n.estRows !== null && <Line label={tr("explain.estimatedPerLoop")}>{exactRows(n.estRows)}</Line>}
          {n.actRows !== null && (
            <Line label={tr("explain.actualPerLoop")}>
              <span className={cn(misestimateTitle(n) && "font-medium text-destructive")} title={misestimateTitle(n)}>
                {exactRows(n.actRows)}
                {ratio !== null && ratio !== 1 && <span className="ml-1 font-normal text-muted-foreground">{tr("explain.ratioInParens", { ratio: ratioText(ratio) })}</span>}
              </span>
            </Line>
          )}
          {n.loops !== null && <Line label={tr("explain.loops")}>{exactRows(n.loops)}</Line>}
          {n.loops === null && n.estLoops !== null && <Line label={tr("explain.estimatedLoops")}>{exactRows(n.estLoops)}</Line>}
          {total !== null && ((n.loops ?? n.estLoops ?? 1) !== 1) && (
            <Line label={n.actRows !== null ? tr("explain.actualTotal") : tr("explain.estimatedTotal")}>{exactRows(Math.round(total))}</Line>
          )}
          {n.docsExamined !== null && <Line label={tr("explain.documentsExamined")}>{exactRows(n.docsExamined)}</Line>}
          {n.keysExamined !== null && <Line label={tr("explain.indexKeysExamined")}>{exactRows(n.keysExamined)}</Line>}
        </Section>

        {(n.timeMs !== null || n.totalCost !== null) && (
          <Section title={analyze ? tr("explain.timeCost") : tr("explain.cost")}>
            {n.selfMs !== null && (
              <Line label={tr("explain.ownTime")}>
                <span className="flex items-center gap-1.5">
                  <HeatBar share={share} />
                  {planMs(n.selfMs)}
                  <span className="text-faint-foreground">{percent(share)}</span>
                </span>
              </Line>
            )}
            {n.timeMs !== null && <Line label={tr("explain.totalTimeChildren")}>{planMs(n.timeMs)}</Line>}
            {n.startupCost !== null && <Line label={tr("explain.startupCost")}>{planCost(n.startupCost)}</Line>}
            {n.totalCost !== null && <Line label={tr("explain.totalCost")}>{planCost(n.totalCost)}</Line>}
            {n.selfCost !== null && n.selfMs === null && (
              <Line label={tr("explain.ownCost")}>
                <span className="flex items-center gap-1.5">
                  <HeatBar share={share} />
                  {planCost(n.selfCost)}
                  <span className="text-faint-foreground">{percent(share)}</span>
                </span>
              </Line>
            )}
          </Section>
        )}

        {n.buffers && (
          <Section title={tr("explain.buffersPages8KB")}>
            <Line label={tr("explain.sharedHit")}>{pages(n.buffers.sharedHit)}</Line>
            <Line label={tr("explain.sharedRead")}>
              <span className={cn(n.buffers.sharedRead > 0 && "text-warning")}>{pages(n.buffers.sharedRead)}</span>
            </Line>
            {n.buffers.sharedDirtied > 0 && <Line label={tr("explain.sharedDirtied")}>{pages(n.buffers.sharedDirtied)}</Line>}
            {n.buffers.sharedWritten > 0 && <Line label={tr("explain.sharedWritten")}>{pages(n.buffers.sharedWritten)}</Line>}
            {(n.buffers.localHit > 0 || n.buffers.localRead > 0) && (
              <Line label={tr("explain.localHitRead")}>
                {exactRows(n.buffers.localHit)} / {exactRows(n.buffers.localRead)}
              </Line>
            )}
            {(n.buffers.tempRead > 0 || n.buffers.tempWritten > 0) && (
              <Line label={tr("explain.tempFilesReadWritten")}>
                <span className="text-warning">
                  {pages(n.buffers.tempRead)} / {pages(n.buffers.tempWritten)}
                </span>
              </Line>
            )}
          </Section>
        )}

        {(n.filter || n.conditions.length > 0) && (
          <Section title={tr("explain.conditions")}>
            {n.conditions.map((c, k) => (
              <Code key={k} label={c.key} value={c.value} onCopy={onCopy} />
            ))}
            {n.filter && (
              <Code
                label={n.removedRows !== null ? tr("explain.filterRowsRemoved", { removedRows: exactRows(n.removedRows) }) : tr("explain.filter")}
                value={n.filter}
                onCopy={onCopy}
              />
            )}
          </Section>
        )}

        {(n.spill || (n.batches ?? 0) > 1 || n.filesort || n.tempTable || n.workersPlanned !== null) && (
          <Section title={tr("explain.memoryParallelism")}>
            {n.spill && <Line label={tr("explain.spilledDisk")}><span className="text-warning">{n.spill}</span></Line>}
            {(n.batches ?? 0) > 1 && <Line label={tr("explain.hashBatches")}><span className="text-warning">{exactRows(n.batches!)}</span></Line>}
            {n.filesort && <Line label={tr("explain.sort")}>Using filesort</Line>}
            {n.tempTable && <Line label={tr("explain.tempTable")}>{tr("common.yes")}</Line>}
            {n.workersPlanned !== null && <Line label={tr("explain.parallelWorkersPlanned")}>{exactRows(n.workersPlanned)}</Line>}
            {n.workersLaunched !== null && <Line label={tr("explain.parallelWorkersLaunched")}>{exactRows(n.workersLaunched)}</Line>}
          </Section>
        )}

        {parent && (
          <Section title={tr("explain.position")}>
            <Line label={tr("explain.parent")}>{parent.label}</Line>
            <Line label={tr("explain.depth")}>{n.depth}</Line>
          </Section>
        )}

        {n.props.length > 0 && (
          <Section title={tr("explain.rawProperties")}>
            <div className="selectable font-mono text-[10.5px]">
              {n.props.map((p, k) => (
                <div key={k} className="flex gap-2 border-b border-border/60 py-0.5 last:border-0">
                  <span className="w-[42%] shrink-0 break-words text-muted-foreground">{p.key}</span>
                  <span className="min-w-0 break-words whitespace-pre-wrap">{p.value}</span>
                </div>
              ))}
            </div>
          </Section>
        )}
      </div>
    </div>
  );
}

function Section({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <section className="mb-3">
      <h4 className="mb-1 text-[10.5px] font-medium tracking-wide text-faint-foreground">{title}</h4>
      {children}
    </section>
  );
}

function Line({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="flex min-h-5 items-center gap-2 tabular-nums">
      <span className="w-[40%] shrink-0 text-muted-foreground">{label}</span>
      <span className="min-w-0 flex-1">{children}</span>
    </div>
  );
}

function Code({ label, value, onCopy }: { label: string; value: string; onCopy: (t: string) => void }) {
  return (
    <div className="group mb-1.5">
      <div className="flex items-center text-muted-foreground">
        {label}
        <button
          type="button"
          className="ml-auto rounded p-0.5 text-faint-foreground opacity-0 group-hover:opacity-100 hover:bg-hover hover:text-foreground"
          title={tr("common.copy")}
          onClick={() => onCopy(value)}
        >
          <Copy className="size-3" />
        </button>
      </div>
      <pre className="selectable mt-0.5 rounded-[4px] bg-muted px-1.5 py-1 font-mono text-[11px] break-all whitespace-pre-wrap">{value}</pre>
    </div>
  );
}
