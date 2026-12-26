// The 表格 / 图表 switch and the chart view's lazy entry. The chart code (ChartView, drawing,
// data) is a separate file loaded the first time a result switches to 图表.
import { lazy, Suspense } from "react";

import type { ChartState } from "@/lib/chart/data";
import { SHORTCUT_LABELS } from "@/lib/commands";
import { traceMark } from "@/lib/trace";
import type { QueryResult } from "@/lib/types";
import { cn } from "@/lib/utils";

import type { PartialInfo } from "./ChartView";
import { tr } from "@/i18n";

const ChartView = lazy(() => import("./ChartView"));

let openedAt = 0;
/** A switch to 图表 (button or ⌥⌘C), for the trace. */
export function markChartOpen() {
  openedAt = performance.now();
  traceMark("chart: open");
}

/** Time of the last switch to 图表 (the trace measures switch → drawn); read once. */
export function takeOpenedAt(): number {
  const t = openedAt;
  openedAt = 0;
  return t;
}

export function LazyChart(props: {
  result: QueryResult;
  state: ChartState;
  onChange: (s: ChartState) => void;
  partial?: PartialInfo | null;
  exportName: string;
}) {
  return (
    <Suspense fallback={<div className="flex h-full items-center justify-center text-xs text-faint-foreground">{tr("chart.loadingChart")}</div>}>
      <ChartView {...props} />
    </Suspense>
  );
}

/** Segmented 表格 | 图表 (MongoDB adds JSON with `extra`). */
export function ChartToggle({
  show,
  onChange,
  extra,
}: {
  show: boolean;
  onChange: (show: boolean) => void;
  /** Options before 图表, e.g. MongoDB's 表格 / JSON; the active one when the chart is off. */
  extra?: { options: { value: string; label: string }[]; value: string; onChange: (v: string) => void };
}) {
  const options = extra?.options ?? [{ value: "table", label: tr("explain.table") }];
  const btn = (active: boolean, label: string, onClick: () => void, title?: string) => (
    <button
      key={label}
      onClick={onClick}
      title={title}
      className={cn(
        "rounded-[4px] px-2 text-[11.5px] whitespace-nowrap text-muted-foreground",
        active && "bg-input text-foreground shadow-[0_0.5px_2px_rgba(0,0,0,0.15)]",
      )}
    >
      {label}
    </button>
  );
  return (
    <div className="inline-flex h-5 shrink-0 rounded-md border border-input-border bg-muted p-px">
      {options.map((o) =>
        btn(!show && (extra ? extra.value === o.value : true), o.label, () => {
          if (show) onChange(false);
          extra?.onChange(o.value);
        }),
      )}
      {btn(show, tr("chart.chart"), () => {
        if (!show) {
          markChartOpen();
          onChange(true);
        }
      }, tr("chart.chartToggle", { toggle_chart: SHORTCUT_LABELS.toggle_chart }))}
    </div>
  );
}
