// A pinned plan next to the current one: total time, cost and rows read, how each table is read,
// operations that came or went, problems solved or new, and the heaviest nodes of each.
import { ArrowRight, CircleCheck, PinOff, TriangleAlert } from "lucide-react";
import { useMemo } from "react";

import { Button } from "@/components/ui/button";
import {
  changeWords,
  compareIssues,
  comparePlans,
  exactRows,
  type Plan,
  planCost,
  planMs,
  type PlanRun,
  planTotal,
  relationName,
  selfShare,
} from "@/lib/explain";
import { cn, formatTime } from "@/lib/utils";

import { HeatBar, KindDot, percent, SeverityIcon } from "./bits";
import { tr } from "@/i18n";

function modeWord(p: Plan): string {
  return p.mode === "analyze" ? tr("explain.analyzed") : tr("explain.estimated");
}

function heaviest(plan: Plan, count = 6) {
  return plan.nodes
    .map((n) => ({ n, share: selfShare(plan, n) }))
    .filter((x) => x.share !== null && x.share > 0)
    .sort((a, b) => b.share! - a.share!)
    .slice(0, count);
}

export function CompareView({ before, after, onUnpin }: { before: PlanRun; after: PlanRun; onUnpin: () => void }) {
  const diff = useMemo(() => comparePlans(before.plan, after.plan), [before, after]);
  const issues = useMemo(() => compareIssues(before.plan, after.plan), [before, after]);
  const sameStatement = before.plan.statement.trim() === after.plan.statement.trim();
  const sameMode = before.plan.mode === after.plan.mode;

  return (
    <div className="h-full overflow-y-auto">
      <div className="mx-auto flex max-w-[980px] flex-col gap-4 p-4 text-xs">
        <div className="grid grid-cols-[1fr_auto_1fr] items-stretch gap-2">
          <RunCard title={tr("explain.pinnedPlan")} run={before} action={
            <Button variant="ghost" size="sm" className="h-5 px-1.5" onClick={onUnpin} title={tr("explain.unpin")}>
              <PinOff />
              {tr("explain.unpin")}</Button>
          } />
          <div className="flex items-center text-faint-foreground">
            <ArrowRight className="size-4" />
          </div>
          <RunCard title={tr("explain.currentPlan")} run={after} />
        </div>

        {(!sameStatement || !sameMode) && (
          <div className="flex items-start gap-1.5 rounded-md border border-warning/40 bg-warning/10 px-2.5 py-1.5 text-foreground/90">
            <TriangleAlert className="mt-px size-3.5 shrink-0 text-warning" />
            <div>
              {!sameStatement && <div>{tr("explain.twoStatementsDifferTakeComparison")}</div>}
              {!sameMode && <div>{tr("explain.oneEstimateOneWasAnalyzed")}</div>}
            </div>
          </div>
        )}

        <section>
          <H>{tr("explain.overall")}</H>
          <table className="w-full border-collapse tabular-nums">
            <thead>
              <tr className="text-[10.5px] text-faint-foreground">
                <th className="w-[28%] py-1 text-left font-normal">{tr("explain.metric")}</th>
                <th className="py-1 text-right font-normal">{tr("explain.pinned")}</th>
                <th className="py-1 text-right font-normal">{tr("explain.current")}</th>
                <th className="w-[26%] py-1 pl-4 text-left font-normal">{tr("explain.change")}</th>
              </tr>
            </thead>
            <tbody>
              {diff.metrics.map((m) => {
                const c = changeWords(m.before, m.after);
                return (
                  <tr key={m.label} className="border-t border-border/70">
                    <td className="py-1.5 text-muted-foreground">{m.label}</td>
                    <td className="py-1.5 text-right">{m.before !== null ? m.format(m.before) : "–"}</td>
                    <td className="py-1.5 text-right font-medium">{m.after !== null ? m.format(m.after) : "–"}</td>
                    <td
                      className={cn(
                        "py-1.5 pl-4",
                        c?.tone === "better" && "text-success",
                        c?.tone === "worse" && "text-destructive",
                        c?.tone === "same" && "text-faint-foreground",
                      )}
                    >
                      {c?.text ?? ""}
                    </td>
                  </tr>
                );
              })}
              <tr className="border-t border-border/70">
                <td className="py-1.5 text-muted-foreground">{tr("explain.issuesFound")}</td>
                <td className="py-1.5 text-right">{before.plan.issues.length}</td>
                <td className="py-1.5 text-right font-medium">{after.plan.issues.length}</td>
                <td className="py-1.5 pl-4 text-muted-foreground">
                  {issues.solved.length > 0 && <span className="text-success">{tr("explain.solved", { solvedCount: issues.solved.length })}</span>}
                  {issues.solved.length > 0 && issues.added.length > 0 && tr("common.commaSep")}
                  {issues.added.length > 0 && <span className="text-destructive">{tr("explain.new", { addedCount: issues.added.length })}</span>}
                </td>
              </tr>
            </tbody>
          </table>
        </section>

        {diff.access.length > 0 && (
          <section>
            <H>{tr("explain.howEachTableRead")}</H>
            <div className="flex flex-col">
              {diff.access.map((a) => (
                <div key={a.table} className={cn("grid grid-cols-[minmax(120px,32%)_1fr_auto_1fr_auto] items-center gap-2 border-t border-border/70 py-1.5", a.changed && "font-medium")}>
                  <span className="truncate font-mono text-[11px]" title={a.table}>{a.table}</span>
                  <span className={cn("min-w-0 truncate", a.changed ? "text-muted-foreground line-through decoration-faint-foreground/60" : "text-muted-foreground")} title={a.before ?? undefined}>
                    {a.before ?? tr("explain.notRead")}
                  </span>
                  <ArrowRight className={cn("size-3 shrink-0", a.changed ? "text-primary" : "text-faint-foreground")} />
                  <span className={cn("min-w-0 truncate", a.changed ? "text-primary" : "text-muted-foreground")} title={a.after ?? undefined}>
                    {a.after ?? tr("explain.noLongerRead")}
                  </span>
                  <span className="shrink-0 text-right text-[11px] font-normal text-muted-foreground tabular-nums">
                    {tr("explain.rows", { before: a.beforeRows !== null ? exactRows(Math.round(a.beforeRows)) : "–", after: a.afterRows !== null ? exactRows(Math.round(a.afterRows)) : "–" })}</span>
                </div>
              ))}
            </div>
          </section>
        )}

        {(diff.added.length > 0 || diff.removed.length > 0) && (
          <section>
            <H>{tr("explain.changesOperations")}</H>
            <div className="flex flex-wrap gap-1.5">
              {diff.removed.map((o) => (
                <span key={`-${o}`} className="rounded-[4px] bg-success/12 px-1.5 py-0.5 text-success">− {o}</span>
              ))}
              {diff.added.map((o) => (
                <span key={`+${o}`} className="rounded-[4px] bg-warning/15 px-1.5 py-0.5 text-warning">+ {o}</span>
              ))}
            </div>
          </section>
        )}

        {(issues.solved.length > 0 || issues.added.length > 0) && (
          <section>
            <H>{tr("explain.issues")}</H>
            {issues.solved.map((i, k) => (
              <div key={`s${k}`} className="flex items-center gap-1.5 py-0.5">
                <CircleCheck className="size-3.5 shrink-0 text-success" />
                <span className="text-muted-foreground line-through decoration-faint-foreground/60">{i.title}</span>
                <span className="text-success">{tr("explain.gone")}</span>
              </div>
            ))}
            {issues.added.map((i, k) => (
              <div key={`a${k}`} className="flex items-center gap-1.5 py-0.5">
                <SeverityIcon severity={i.severity} />
                <span>{i.title}</span>
                <span className="text-destructive">{tr("explain.newLabel")}</span>
              </div>
            ))}
          </section>
        )}

        <section>
          <H>{tr("explain.heaviestNodesShareOwn", { measure: planTotal(after.plan)?.by === "time" ? tr("explain.time") : tr("explain.cost") })}</H>
          <div className="grid grid-cols-2 gap-4">
            <Heaviest plan={before.plan} />
            <Heaviest plan={after.plan} />
          </div>
        </section>
      </div>
    </div>
  );
}

function H({ children }: { children: React.ReactNode }) {
  return <h3 className="mb-1.5 text-[11px] font-semibold text-muted-foreground">{children}</h3>;
}

function RunCard({ title, run, action }: { title: string; run: PlanRun; action?: React.ReactNode }) {
  const p = run.plan;
  return (
    <div className="min-w-0 rounded-md border border-border px-3 py-2">
      <div className="flex items-center gap-1.5">
        <span className="font-semibold">{title}</span>
        <span className={cn("rounded-[3px] border px-1 text-[10px]", p.mode === "analyze" ? "border-warning/50 text-warning" : "border-primary/40 text-primary")}>
          {modeWord(p)}
        </span>
        <span className="text-faint-foreground">{formatTime(run.at)}</span>
        <span className="ml-auto">{action}</span>
      </div>
      <div className="mt-1 truncate font-mono text-[11px] text-muted-foreground" title={p.statement}>
        {p.statement.replace(/\s+/g, " ")}
      </div>
      <div className="mt-1 flex flex-wrap gap-x-3 text-muted-foreground tabular-nums">
        {p.summary.totalMs !== null && <span>{tr("explain.timeTotalms", { totalMs: planMs(p.summary.totalMs) })}</span>}
        {p.summary.totalCost !== null && <span>{tr("explain.costTotalcost", { totalCost: planCost(p.summary.totalCost) })}</span>}
        <span>{tr("explain.nodes", { nodesCount: p.nodes.length })}</span>
      </div>
    </div>
  );
}

function Heaviest({ plan }: { plan: Plan }) {
  const list = heaviest(plan);
  if (list.length === 0) return <div className="text-faint-foreground">{tr("explain.noTimingCostData")}</div>;
  return (
    <div className="flex min-w-0 flex-col">
      {list.map(({ n, share }) => (
        <div key={n.id} className="flex min-w-0 items-center gap-1.5 border-t border-border/70 py-1">
          <KindDot kind={n.kind} />
          <span className="shrink-0 font-medium">{n.label}</span>
          <span className="min-w-0 flex-1 truncate font-mono text-[11px] text-muted-foreground">{relationName(n) ?? ""}</span>
          <HeatBar share={share} />
          <span className="w-8 shrink-0 text-right text-muted-foreground tabular-nums">{percent(share)}</span>
        </div>
      ))}
    </div>
  );
}
