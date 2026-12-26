// A query result (or table page) as a chart. Loaded on demand the first time a result switches
// to 图表; no chart library: lib/chart/data.ts builds the series, ./draw.ts paints them on a
// canvas (and into PNG / SVG for export).
import {
  ChartArea,
  ChartBar,
  ChartColumn,
  ChartLine,
  ChartPie,
  ChartScatter,
  Check,
  ChevronDown,
  Copy,
  ImageDown,
  Loader2,
  ZoomOut,
} from "lucide-react";
import {
  memo,
  type ReactNode,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";

import { Button } from "@/components/ui/button";
import { useColorScheme } from "@/hooks/useColorScheme";
import { api, toDbError } from "@/lib/api";
import {
  AGG_LABELS,
  aggLabel,
  type Agg,
  type Bucket,
  BUCKET_LABELS,
  bucketLabel,
  build,
  type Built,
  CHART_TYPES,
  type ChartSpec,
  type ChartState,
  type ChartType,
  classify,
  type ColInfo,
  defaultTopN,
  maxTopN,
  formatValue,
  resolveSpec,
  type Series,
  typeBlocked,
  visibleSeries,
} from "@/lib/chart/data";
import { traceMark } from "@/lib/trace";
import type { QueryResult } from "@/lib/types";
import { basename, cn } from "@/lib/utils";
import { saveDialog } from "@/lib/saveDialog";

import { takeOpenedAt } from "./lazy";
import {
  CanvasPainter,
  DARK,
  drawChart,
  type Frame,
  hoverAt,
  type HoverInfo,
  legendItems,
  LIGHT,
  type ChartTheme,
  SvgPainter,
} from "./draw";
import { tr } from "@/i18n";

const TYPE_ICONS: Record<ChartType, typeof ChartLine> = {
  line: ChartLine,
  area: ChartArea,
  bar: ChartColumn,
  hbar: ChartBar,
  scatter: ChartScatter,
  pie: ChartPie,
};

const ROLE_LABEL: Record<string, string> = {
  get time() { return tr("status.time"); },
  get number() { return tr("chart.number"); },
  get category() { return tr("chart.category"); },
};

/** Rows loaded so far when the result has more (or a table page): what was drawn, how to get the rest. */
export interface PartialInfo {
  /** "只画了已加载的 N 行" / "只画了当前页的 N 行". */
  text: string;
  /** 全部加载 (query results), or opening all rows elsewhere (table pages). */
  onLoadAll?: () => void;
  loadAllLabel?: string;
  loadAllTitle?: string;
  /** Loading all rows now: shows the count and a stop button. */
  loading?: boolean;
  onStop?: () => void;
}

interface Props {
  result: QueryResult;
  state: ChartState;
  onChange: (s: ChartState) => void;
  partial?: PartialInfo | null;
  /** File name of exports (without extension). */
  exportName: string;
}

export default function ChartView({
  result,
  state,
  onChange,
  partial,
  exportName,
}: Props) {
  const scheme = useColorScheme();
  const theme = scheme === "dark" ? DARK : LIGHT;
  const cols = useMemo(() => classify(result), [result]);
  const resolved = useMemo(
    () => resolveSpec(result, cols, state.spec),
    [result, cols, state.spec],
  );
  const spec = resolved.spec;
  // Hiding a series only needs a rebuild when the others stack on it.
  const buildSpec = useMemo(
    () => (spec && !spec.stacked ? { ...spec, hidden: [] } : spec),
    [spec],
  );
  const buildKey = JSON.stringify(buildSpec);
  const buildMs = useRef(0);
  const size = useRef<{ w: number; h: number } | null>(null);
  const { built, hint } = useMemo(() => {
    if (!buildSpec) return { built: null, hint: resolved.hint };
    const t = performance.now();
    const out = build(result, cols, buildSpec);
    buildMs.current = performance.now() - t;
    return out;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [result, cols, buildKey]);

  const set = (patch: Partial<ChartSpec>) => {
    if (!spec) return;
    onChange({ show: true, spec: { ...spec, ...patch } });
  };

  const [domain, setDomain] = useState<[number, number] | null>(null);
  // A new chart or new data starts unzoomed.
  useEffect(() => setDomain(null), [built]);

  return (
    <div className="flex h-full min-h-0 flex-col">
      <Toolbar
        cols={cols}
        spec={spec}
        built={built}
        onSet={set}
        onPick={(s) => onChange({ show: true, spec: s })}
        exportName={exportName}
        exportArgs={
          built
            ? {
                built,
                domain,
                hidden: new Set(spec?.hidden ?? []),
                theme,
                size: () => size.current,
              }
            : null
        }
      />
      {partial && <PartialBar partial={partial} />}
      {built && spec ? (
        <>
          <Legend
            built={built}
            theme={theme}
            hidden={spec.hidden}
            onToggle={(key) =>
              set({
                hidden: spec.hidden.includes(key)
                  ? spec.hidden.filter((k) => k !== key)
                  : [...spec.hidden, key],
              })
            }
          />
          <div className="relative flex min-h-0 flex-1 flex-col">
            <Canvas
              built={built}
              theme={theme}
              hidden={spec.hidden}
              domain={domain}
              sizeRef={size}
              onZoom={setDomain}
              onDrawn={(ms) => {
                // "since switch" only right after 表格 → 图表 (not for redraws after a change).
                const opened = takeOpenedAt();
                const since = opened ? `, since switch ${(performance.now() - opened).toFixed(0)} ms` : "";
                traceMark(
                  `chart: drawn ${result.rows.length} rows, ${built.points} points, build ${buildMs.current.toFixed(1)} ms, draw ${ms.toFixed(1)} ms${since}`,
                );
              }}
            />
            {/* Over the chart's corner, so zooming does not move the toolbar or resize the plot. */}
            {domain && (
              <Button
                variant="secondary"
                size="sm"
                className="absolute top-1 right-3 h-6 px-1.5 text-xs shadow-sm"
                onClick={() => setDomain(null)}
                title={tr("chart.resetFullRangeDoubleClick")}
              >
                <ZoomOut />
                {tr("chart.reset")}</Button>
            )}
          </div>
          {built.notes.length > 0 && (
            <div className="shrink-0 space-y-0.5 border-t border-border px-3 py-1.5 text-[11px] leading-snug text-muted-foreground">
              {built.notes.map((n) => (
                <div key={n}>{n}</div>
              ))}
            </div>
          )}
        </>
      ) : (
        <div className="flex min-h-0 flex-1 items-center justify-center p-6">
          <div className="max-w-[460px] text-center text-[12.5px] leading-relaxed text-muted-foreground">
            {hint ?? tr("chart.chooseXYAxesChart")}
          </div>
        </div>
      )}
    </div>
  );
}

function PartialBar({ partial }: { partial: PartialInfo }) {
  return (
    <div className="flex h-7 shrink-0 items-center gap-2 border-b border-border bg-muted/50 px-3 text-[11.5px] text-muted-foreground">
      <span className="truncate">{partial.text}</span>
      {partial.loading ? (
        <Button
          variant="ghost"
          size="sm"
          className="h-5 px-1.5 text-xs"
          onClick={partial.onStop}
          title={tr("chart.stopAfterCurrentBatchRead")}
        >
          <Loader2 className="animate-spin" />
          {tr("tabs.stop")}</Button>
      ) : (
        partial.onLoadAll && (
          <Button
            variant="ghost"
            size="sm"
            className="h-5 px-1.5 text-xs text-primary"
            onClick={partial.onLoadAll}
            title={partial.loadAllTitle}
          >
            {partial.loadAllLabel ?? tr("tabs.loadAll")}
          </Button>
        )
      )}
    </div>
  );
}

// ---- Toolbar ----------------------------------------------------------------------------------

const selectCls =
  "h-6 max-w-[150px] appearance-none truncate rounded-md border border-border bg-transparent pr-5 pl-1.5 text-xs text-foreground hover:bg-hover";

function Select<T extends string>({
  value,
  onChange,
  options,
  title,
  disabled,
}: {
  value: T;
  onChange: (v: T) => void;
  options: { value: T; label: string }[];
  title?: string;
  disabled?: boolean;
}) {
  return (
    <label className="relative flex items-center" title={title}>
      <select
        value={value}
        disabled={disabled}
        onChange={(e) => onChange(e.target.value as T)}
        className={cn(selectCls, disabled && "opacity-50")}
      >
        {options.map((o) => (
          <option key={o.value} value={o.value}>
            {o.label}
          </option>
        ))}
      </select>
      <ChevronDown className="pointer-events-none absolute right-1 size-3 text-muted-foreground" />
    </label>
  );
}

/** A small popover anchored under its button; closes on outside click and Esc. */
function Pop({
  label,
  title,
  children,
  align = "left",
  active,
}: {
  label: ReactNode;
  title?: string;
  children: ReactNode;
  align?: "left" | "right";
  active?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const down = (e: MouseEvent) => {
      if (!ref.current?.contains(e.target as Node)) setOpen(false);
    };
    const key = (e: KeyboardEvent) => e.key === "Escape" && setOpen(false);
    window.addEventListener("mousedown", down, true);
    window.addEventListener("keydown", key, true);
    return () => {
      window.removeEventListener("mousedown", down, true);
      window.removeEventListener("keydown", key, true);
    };
  }, [open]);
  return (
    <div ref={ref} className="relative">
      <button
        onClick={() => setOpen((o) => !o)}
        title={title}
        aria-expanded={open}
        className={cn(
          "flex h-6 max-w-[220px] items-center gap-1 rounded-md border border-border px-1.5 text-xs hover:bg-hover",
          (open || active) && "bg-active",
        )}
      >
        <span className="truncate">{label}</span>
        <ChevronDown className="size-3 shrink-0 text-muted-foreground" />
      </button>
      {open && (
        <div
          className={cn(
            "absolute top-full z-50 mt-1 min-w-48 rounded-md border border-border bg-popover p-1 text-popover-foreground shadow-popover",
            align === "right" ? "right-0" : "left-0",
          )}
          // Items marked data-close (actions, not settings) close the menu.
          onClick={(e) =>
            (e.target as Element).closest("[data-close]") && setOpen(false)
          }
        >
          {children}
        </div>
      )}
    </div>
  );
}

function CheckItem({
  checked,
  onClick,
  children,
  disabled,
  hint,
}: {
  checked: boolean;
  onClick: () => void;
  children: ReactNode;
  disabled?: boolean;
  hint?: string;
}) {
  return (
    <button
      role="menuitemcheckbox"
      aria-checked={checked}
      disabled={disabled}
      onClick={onClick}
      title={hint}
      className="flex w-full items-center gap-1.5 rounded-[5px] px-2 py-1 text-left text-[12px] hover:bg-hover disabled:opacity-50 disabled:hover:bg-transparent"
    >
      <span className="flex size-3.5 shrink-0 items-center justify-center">
        {checked && <Check className="size-3.5 text-primary" />}
      </span>
      <span className="min-w-0 flex-1 truncate">{children}</span>
    </button>
  );
}

const Label = ({ children }: { children: ReactNode }) => (
  <span className="text-[11px] text-muted-foreground">{children}</span>
);
const Sep = () => <span className="mx-0.5 h-4 w-px shrink-0 bg-border" />;

function Toolbar({
  cols,
  spec,
  built,
  onSet,
  onPick,
  exportName,
  exportArgs,
}: {
  cols: ColInfo[];
  spec: ChartSpec | null;
  built: Built | null;
  onSet: (p: Partial<ChartSpec>) => void;
  onPick: (s: ChartSpec) => void;
  exportName: string;
  exportArgs: ExportArgs | null;
}) {
  const usable = cols.filter((c) => c.role !== "none");
  const numbers = usable.filter((c) => c.role === "number");
  const xCol = spec ? usable.find((c) => c.name === spec.x) : undefined;
  const base: ChartSpec = spec ?? {
    type: "bar",
    x: null,
    y: [],
    group: null,
    agg: "auto",
    bucket: "auto",
    stacked: false,
    yZero: true,
    yLog: false,
    topN: 0,
    hidden: [],
  };
  const setOrPick = (p: Partial<ChartSpec>) =>
    spec ? onSet(p) : onPick({ ...base, ...p });
  const countOnly = !!spec && spec.y.length === 0;
  const pieSuggested =
    built &&
    spec?.type === "bar" &&
    built.series.length === 1 &&
    built.xRole === "category" &&
    (built.categories?.length ?? 99) <= 12;
  const stackable =
    spec &&
    (spec.type === "bar" || spec.type === "hbar" || spec.type === "area") &&
    (built?.series.length ?? 0) > 1;

  return (
    <div className="flex min-h-9 shrink-0 flex-wrap items-center gap-x-1.5 gap-y-1 border-b border-border px-2 py-1">
      <div
        className="flex h-6 items-center rounded-md border border-input-border bg-muted p-0.5"
        role="radiogroup"
        aria-label={tr("chart.chartType")}
      >
        {CHART_TYPES.map(({ type, label }) => {
          const Icon = TYPE_ICONS[type];
          const blocked = spec ? typeBlocked(type, spec, cols) : null;
          const on = spec?.type === type;
          return (
            <button
              key={type}
              role="radio"
              aria-checked={on}
              aria-label={label}
              disabled={!!blocked && !on}
              onClick={() =>
                setOrPick({
                  type,
                  ...(type === "scatter" ? { yZero: false } : {}),
                })
              }
              title={
                blocked
                  ? tr("chart.labelColonBlocked", { label, blocked })
                  : type === "pie" && pieSuggested
                    ? tr("chart.fewCategoriesPieChartWorks", { label })
                    : label
              }
              className={cn(
                "relative flex h-5 w-6 items-center justify-center rounded-[4px] text-muted-foreground hover:text-foreground disabled:opacity-35 disabled:hover:text-muted-foreground",
                on &&
                  "bg-input text-foreground shadow-[0_0.5px_2px_rgba(0,0,0,0.15)]",
              )}
            >
              <Icon className="size-3.5" />
              {type === "pie" && pieSuggested && (
                <span className="absolute top-0.5 right-0.5 size-1 rounded-full bg-primary" />
              )}
            </button>
          );
        })}
      </div>
      <Sep />
      <Label>X</Label>
      <Select
        value={spec?.x ?? ""}
        title={tr("chart.xAxis")}
        onChange={(x) =>
          setOrPick({
            x: x || null,
            y: (spec?.y ?? []).filter((y) => y !== x),
            group: spec?.group === x ? null : (spec?.group ?? null),
            bucket: "auto",
            hidden: [],
          })
        }
        options={[
          ...(spec?.x ? [] : [{ value: "", label: tr("chart.chooseColumn") }]),
          ...usable.map((c) => ({
            value: c.name,
            label: tr("chart.nameWithRole", { name: c.name, ROLE_LABEL: ROLE_LABEL[c.role] }),
          })),
        ]}
      />
      <Label>Y</Label>
      <Pop
        label={spec && spec.y.length > 0 ? spec.y.join(tr("common.listSep")) : tr("mongo.count")}
        title={tr("chart.yAxisPickSeveralColumns")}
      >
        <div className="px-2 pt-0.5 pb-1 text-[10.5px] text-faint-foreground">
          {tr("chart.numericColumnsMultipleAllowed")}</div>
        {numbers.length === 0 && (
          <div className="px-2 py-1 text-[12px] text-muted-foreground">
            {tr("chart.noNumericColumnsSoOnly")}</div>
        )}
        {numbers.map((c) => {
          const on = !!spec?.y.includes(c.name);
          return (
            <CheckItem
              key={c.name}
              checked={on}
              disabled={c.name === spec?.x}
              hint={c.name === spec?.x ? tr("chart.thisIsXAxis") : undefined}
              onClick={() =>
                setOrPick({
                  y: on
                    ? (spec?.y ?? []).filter((y) => y !== c.name)
                    : [...(spec?.y ?? []), c.name],
                  hidden: [],
                })
              }
            >
              {c.name}
              {c.id && <span className="ml-1 text-faint-foreground">{tr("dataDiff.key")}</span>}
            </CheckItem>
          );
        })}
        <div className="mx-1 my-1 h-px bg-border" />
        <CheckItem
          checked={countOnly}
          onClick={() => setOrPick({ y: [], hidden: [] })}
        >
          {tr("chart.noneCountRowsEachX")}</CheckItem>
      </Pop>
      <Label>{tr("chart.group")}</Label>
      <Select
        value={spec?.group ?? ""}
        title={tr("chart.groupColumnOneLineSet")}
        onChange={(g) => setOrPick({ group: g || null, hidden: [] })}
        options={[
          { value: "", label: tr("chart.noGrouping") },
          ...usable
            .filter((c) => c.name !== spec?.x && c.role !== "number")
            .map((c) => ({ value: c.name, label: c.name })),
          ...usable
            .filter((c) => c.name !== spec?.x && c.role === "number")
            .map((c) => ({ value: c.name, label: tr("chart.nameNumber", { name: c.name }) })),
        ]}
      />
      <Sep />
      <Label>{tr("mongo.aggregate")}</Label>
      <Select<Agg>
        value={spec?.agg ?? "auto"}
        title={
          countOnly
            ? tr("chart.noYColumnChosenCounting")
            : tr("chart.howCombineDuplicateXValues")
        }
        disabled={!spec}
        onChange={(agg) => setOrPick({ agg })}
        options={[
          { value: "auto", label: spec ? aggLabel(spec, built) : tr("tabs.auto") },
          ...(Object.keys(AGG_LABELS) as Exclude<Agg, "auto">[]).map((a) => ({
            value: a,
            label: AGG_LABELS[a],
          })),
        ]}
      />
      {xCol?.role === "time" && (
        <Select<Bucket>
          value={spec?.bucket ?? "auto"}
          title={tr("chart.howLongEachTimeBucket")}
          onChange={(bucket) => setOrPick({ bucket })}
          options={[
            { value: "auto", label: spec ? bucketLabel(spec, built) : tr("tabs.auto") },
            ...(Object.keys(BUCKET_LABELS) as Exclude<Bucket, "auto">[]).map(
              (b) => ({ value: b, label: BUCKET_LABELS[b] }),
            ),
          ]}
        />
      )}
      {stackable && (
        <button
          onClick={() => onSet({ stacked: !spec!.stacked })}
          aria-pressed={spec!.stacked}
          className={cn(
            "h-6 rounded-md border border-border px-1.5 text-xs hover:bg-hover",
            spec!.stacked && "border-primary/50 bg-selection",
          )}
          title={tr("chart.stackSeriesTopEachOther")}
        >
          {tr("chart.stacked")}</button>
      )}
      {spec && spec.type !== "pie" && (
        <Pop label={tr("chart.yAxis")} title={tr("chart.yAxisOriginLogScale")}>
          <CheckItem
            checked={spec.yZero && !spec.yLog}
            disabled={spec.yLog || spec.type === "bar" || spec.type === "hbar"}
            hint={
              spec.type === "bar" || spec.type === "hbar"
                ? tr("chart.barsAlways")
                : undefined
            }
            onClick={() => onSet({ yZero: true })}
          >
            {tr("chart.start")}</CheckItem>
          <CheckItem
            checked={
              !spec.yZero &&
              !spec.yLog &&
              spec.type !== "bar" &&
              spec.type !== "hbar"
            }
            disabled={
              spec.yLog ||
              spec.type === "bar" ||
              spec.type === "hbar" ||
              spec.type === "area"
            }
            onClick={() => onSet({ yZero: false })}
          >
            {tr("chart.autoDataRange")}</CheckItem>
          <div className="mx-1 my-1 h-px bg-border" />
          <CheckItem
            checked={spec.yLog}
            onClick={() => onSet({ yLog: !spec.yLog })}
            hint={tr("chart.onlyValuesAbove0Drawn")}
          >
            {tr("chart.logScale")}</CheckItem>
          {built?.xRole === "category" && (
            <>
              <div className="mx-1 my-1 h-px bg-border" />
              <div className="flex items-center gap-1.5 px-2 py-1 text-[12px]">
                {tr("ai.up")}<input
                  type="number"
                  min={2}
                  max={500}
                  defaultValue={spec.topN || defaultTopN(spec.type)}
                  onBlur={(e) =>
                    onSet({
                      topN: Math.max(
                        2,
                        Math.min(
                          500,
                          Math.round(+e.target.value) || defaultTopN(spec.type),
                        ),
                      ),
                    })
                  }
                  onKeyDown={(e) =>
                    e.key === "Enter" && (e.target as HTMLInputElement).blur()
                  }
                  className="h-5 w-14 rounded border border-input-border bg-input px-1 text-right text-[12px] tabular-nums"
                />
                {tr("chart.categoriesRestMergedIntoOther")}</div>
            </>
          )}
        </Pop>
      )}
      {spec?.type === "pie" && built && (
        <Pop label={tr("chart.categories")} title={tr("chart.mostCategoriesDraw")}>
          <div className="flex items-center gap-1.5 px-2 py-1 text-[12px]">
            {tr("ai.up")}<input
              type="number"
              min={2}
              max={maxTopN("pie")}
              defaultValue={Math.min(maxTopN("pie"), spec.topN || defaultTopN("pie"))}
              onBlur={(e) =>
                onSet({
                  topN: Math.max(
                    2,
                    Math.min(
                      maxTopN("pie"),
                      Math.round(+e.target.value) || defaultTopN("pie"),
                    ),
                  ),
                })
              }
              onKeyDown={(e) =>
                e.key === "Enter" && (e.target as HTMLInputElement).blur()
              }
              className="h-5 w-14 rounded border border-input-border bg-input px-1 text-right text-[12px] tabular-nums"
            />
            {tr("chart.slicesRestMergedIntoOther")}</div>
        </Pop>
      )}
      <div className="ml-auto flex items-center gap-1">
        <ExportMenu name={exportName} args={exportArgs} />
      </div>
    </div>
  );
}

// ---- Legend -----------------------------------------------------------------------------------

function Legend({
  built,
  theme,
  hidden,
  onToggle,
}: {
  built: Built;
  theme: ChartTheme;
  hidden: string[];
  onToggle: (key: string) => void;
}) {
  const items = legendItems(built, theme);
  if (items.length < 2) return null;
  return (
    <div className="flex max-h-16 shrink-0 flex-wrap gap-x-3 gap-y-0.5 overflow-y-auto px-3 pt-2 text-[11.5px]">
      {items.map((it) => {
        const off = hidden.includes(it.key);
        return (
          <button
            key={it.key}
            onClick={() => onToggle(it.key)}
            title={off ? tr("chart.clickShow") : tr("chart.clickHide")}
            className={cn(
              "flex max-w-[220px] items-center gap-1.5 rounded px-0.5 hover:bg-hover",
              off && "text-faint-foreground line-through",
            )}
          >
            <span
              className="size-2.5 shrink-0 rounded-[3px]"
              style={{
                background: off ? "transparent" : it.color,
                boxShadow: off ? `inset 0 0 0 1px ${it.color}` : undefined,
              }}
            />
            <span className="truncate">{it.name}</span>
          </button>
        );
      })}
    </div>
  );
}

// ---- Canvas, hover and zoom -------------------------------------------------------------------

/** Points drawn per series: about two per pixel, re-sampled when zoomed. */
const sampleTarget = (w: number) =>
  Math.max(600, Math.min(4000, Math.round(w * 2)));

const Canvas = memo(function Canvas({
  built,
  theme,
  hidden,
  domain,
  sizeRef,
  onZoom,
  onDrawn,
}: {
  built: Built;
  theme: ChartTheme;
  hidden: string[];
  domain: [number, number] | null;
  sizeRef: React.MutableRefObject<{ w: number; h: number } | null>;
  onZoom: (d: [number, number] | null) => void;
  onDrawn: (ms: number) => void;
}) {
  const wrap = useRef<HTMLDivElement>(null);
  const main = useRef<HTMLCanvasElement>(null);
  const over = useRef<HTMLCanvasElement>(null);
  const tip = useRef<HTMLDivElement>(null);
  const [size, setSize] = useState<{ w: number; h: number } | null>(null);
  const frame = useRef<Frame | null>(null);
  const shown = useRef<Series[]>([]);
  const firstDraw = useRef(true);
  const hiddenSet = useMemo(() => new Set(hidden), [hidden]);
  const [hover, setHover] = useState<HoverInfo | null>(null);
  const drag = useRef<{ x0: number; x1: number } | null>(null);
  const raf = useRef(0);
  const lastPointer = useRef<{ x: number; y: number } | null>(null);

  useLayoutEffect(() => {
    const el = wrap.current;
    if (!el) return;
    const ro = new ResizeObserver(() => {
      const r = el.getBoundingClientRect();
      setSize((s) =>
        s && s.w === Math.floor(r.width) && s.h === Math.floor(r.height)
          ? s
          : { w: Math.floor(r.width), h: Math.floor(r.height) },
      );
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const continuous = built.xRole !== "category" && built.spec.type !== "pie";

  useLayoutEffect(() => {
    const c = main.current;
    sizeRef.current = size;
    if (!c || !size || size.w < 20 || size.h < 20) return;
    const t = performance.now();
    const dpr = window.devicePixelRatio || 1;
    for (const cv of [c, over.current!]) {
      cv.width = Math.round(size.w * dpr);
      cv.height = Math.round(size.h * dpr);
      cv.style.width = `${size.w}px`;
      cv.style.height = `${size.h}px`;
    }
    const ctx = c.getContext("2d")!;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, size.w, size.h);
    const series = visibleSeries(built, domain, sampleTarget(size.w));
    shown.current = series;
    frame.current = drawChart(new CanvasPainter(ctx), built, series, {
      w: size.w,
      h: size.h,
      theme,
      domain,
      hidden: hiddenSet,
    });
    const ms = performance.now() - t;
    if (firstDraw.current) {
      firstDraw.current = false;
      onDrawn(ms);
    } else if (domain) traceMark(`chart: zoom drawn ${ms.toFixed(1)} ms`);
    setHover(null);
    paintOverlay(null);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [built, size, theme, domain, hiddenSet]);

  function paintOverlay(h: HoverInfo | null) {
    const c = over.current;
    if (!c || !size) return;
    const ctx = c.getContext("2d")!;
    const dpr = window.devicePixelRatio || 1;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, size.w, size.h);
    const f = frame.current;
    if (!f) return;
    const { plot } = f;
    const d = drag.current;
    if (d) {
      const a = Math.max(plot.x, Math.min(d.x0, d.x1));
      const b = Math.min(plot.x + plot.w, Math.max(d.x0, d.x1));
      ctx.fillStyle = theme.selection;
      ctx.fillRect(a, plot.y, b - a, plot.h);
      return;
    }
    if (!h) return;
    if (h.x !== undefined && built.spec.type !== "scatter") {
      const x = Math.round(f.px(h.x)) + 0.5;
      ctx.strokeStyle = theme.crosshair;
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(x, plot.y);
      ctx.lineTo(x, plot.y + plot.h);
      ctx.stroke();
    }
    if (h.slot !== undefined && f.slot) {
      const at = f.px(h.slot);
      ctx.fillStyle = theme.grid;
      if (f.horizontal)
        ctx.fillRect(plot.x, at - f.slot.size / 2, plot.w, f.slot.size);
      else ctx.fillRect(at - f.slot.size / 2, plot.y, f.slot.size, plot.h);
    }
    if (h.sliceIndex !== undefined && f.pie) {
      const s = f.pie.angles.find((a) => a.i === h.sliceIndex);
      if (s) {
        ctx.beginPath();
        ctx.arc(
          f.pie.cx,
          f.pie.cy,
          f.pie.r1 + 4,
          s.a0 - Math.PI / 2,
          s.a1 - Math.PI / 2,
        );
        ctx.arc(
          f.pie.cx,
          f.pie.cy,
          f.pie.r1 + 1,
          s.a1 - Math.PI / 2,
          s.a0 - Math.PI / 2,
          true,
        );
        ctx.closePath();
        ctx.fillStyle = theme.crosshair;
        ctx.fill();
      }
    }
    for (const p of h.points) {
      ctx.beginPath();
      ctx.arc(p.x, p.y, 4, 0, Math.PI * 2);
      ctx.fillStyle = p.color;
      ctx.fill();
      ctx.lineWidth = 2;
      ctx.strokeStyle = theme.bg;
      ctx.stroke();
    }
  }

  const fmt = (v: number) => formatValue(built, v);

  const onMove = (e: React.PointerEvent) => {
    const r = e.currentTarget.getBoundingClientRect();
    lastPointer.current = { x: e.clientX - r.left, y: e.clientY - r.top };
    if (raf.current) return;
    raf.current = requestAnimationFrame(() => {
      raf.current = 0;
      const p = lastPointer.current;
      const f = frame.current;
      if (!p || !f) return;
      if (drag.current) {
        drag.current.x1 = p.x;
        paintOverlay(null);
        return;
      }
      const h = hoverAt(
        built,
        shown.current,
        f,
        theme,
        hiddenSet,
        p.x,
        p.y,
        fmt,
      );
      paintOverlay(h);
      setHover(h);
      const el = tip.current;
      if (el && h && size) {
        // Next to the pointer, flipped near the edges.
        const w = el.offsetWidth || 160;
        const hh = el.offsetHeight || 40;
        const left = p.x + 14 + w > size.w ? p.x - 14 - w : p.x + 14;
        const top = Math.max(4, Math.min(size.h - hh - 4, p.y - hh / 2));
        el.style.transform = `translate(${Math.max(4, left)}px, ${top}px)`;
      }
    });
  };

  const onDown = (e: React.PointerEvent) => {
    const f = frame.current;
    if (!continuous || !f || e.button !== 0) return;
    const r = e.currentTarget.getBoundingClientRect();
    const x = e.clientX - r.left;
    const y = e.clientY - r.top;
    if (
      x < f.plot.x ||
      x > f.plot.x + f.plot.w ||
      y < f.plot.y ||
      y > f.plot.y + f.plot.h
    )
      return;
    e.currentTarget.setPointerCapture(e.pointerId);
    drag.current = { x0: x, x1: x };
    setHover(null);
  };

  const onUp = () => {
    const d = drag.current;
    const f = frame.current;
    drag.current = null;
    paintOverlay(null);
    if (!d || !f || Math.abs(d.x1 - d.x0) < 6) return;
    const a = f.xAt(Math.max(f.plot.x, Math.min(d.x0, d.x1)));
    const b = f.xAt(Math.min(f.plot.x + f.plot.w, Math.max(d.x0, d.x1)));
    if (b > a) onZoom([a, b]);
  };

  return (
    <div ref={wrap} className="relative min-h-0 flex-1 overflow-hidden">
      <canvas ref={main} className="absolute inset-0" />
      <canvas
        ref={over}
        className={cn("absolute inset-0", continuous && "cursor-crosshair")}
        onPointerMove={onMove}
        onPointerDown={onDown}
        onPointerUp={onUp}
        onPointerLeave={() => {
          if (drag.current) return;
          setHover(null);
          paintOverlay(null);
        }}
        onDoubleClick={() => continuous && onZoom(null)}
      />
      <div
        ref={tip}
        className={cn(
          "pointer-events-none absolute top-0 left-0 z-10 max-w-[320px] rounded-md border border-border bg-popover px-2 py-1.5 text-[11.5px] text-popover-foreground shadow-popover",
          !hover && "invisible",
        )}
      >
        {hover && (
          <>
            <div className="mb-0.5 truncate font-medium">{hover.title}</div>
            {hover.rows.slice(0, 16).map((r) => (
              <div
                key={r.key}
                className="flex items-center gap-1.5 leading-[1.55]"
              >
                <span
                  className="size-2 shrink-0 rounded-[2px]"
                  style={{ background: r.color }}
                />
                <span className="min-w-0 flex-1 truncate text-muted-foreground">
                  {r.name}
                </span>
                <span className="ml-3 shrink-0 tabular-nums">{r.value}</span>
              </div>
            ))}
            {hover.rows.length > 16 && (
              <div className="text-faint-foreground">
                {tr("chart.more", { rowsCount: hover.rows.length - 16 })}</div>
            )}
            {hover.total !== undefined && (
              <div className="mt-0.5 flex items-center gap-1.5 border-t border-border pt-0.5 leading-[1.55]">
                <span className="min-w-0 flex-1 text-muted-foreground">{tr("status.total")}</span>
                <span className="ml-3 shrink-0 font-medium tabular-nums">{hover.total}</span>
              </div>
            )}
          </>
        )}
      </div>
    </div>
  );
});

// ---- Export -----------------------------------------------------------------------------------

interface ExportArgs {
  built: Built;
  domain: [number, number] | null;
  hidden: Set<string>;
  theme: ChartTheme;
  /** The chart's size on screen. */
  size: () => { w: number; h: number } | null;
}

type Background = "theme" | "white" | "dark" | "none";
const BG_LABELS: Record<Background, string> = {
  get theme() { return tr("chart.followAppearance"); },
  get white() { return tr("chart.white"); },
  get dark() { return tr("chart.dark"); },
  get none() { return tr("chart.transparent"); },
};
const BG_KEY = "chart.exportBackground";

function readBg(): Background {
  try {
    const v = localStorage.getItem(BG_KEY);
    if (v && v in BG_LABELS) return v as Background;
  } catch {
    // Storage unavailable.
  }
  return "theme";
}

function render(
  args: ExportArgs,
  bg: Background,
  w: number,
): { theme: ChartTheme; fill: string | null; series: Series[] } {
  const theme = bg === "white" ? LIGHT : bg === "dark" ? DARK : args.theme;
  const fill = bg === "none" ? null : theme.bg;
  return {
    theme,
    fill,
    series: visibleSeries(args.built, args.domain, Math.max(2000, w * 2)),
  };
}

async function pngBlob(
  args: ExportArgs,
  bg: Background,
  w: number,
  h: number,
): Promise<Blob> {
  const { theme, fill, series } = render(args, bg, w);
  const scale = 2;
  const c = document.createElement("canvas");
  c.width = w * scale;
  c.height = h * scale;
  const ctx = c.getContext("2d");
  if (!ctx) throw new Error(tr("er.couldntCreateCanvas"));
  ctx.scale(scale, scale);
  if (fill) {
    ctx.fillStyle = fill;
    ctx.fillRect(0, 0, w, h);
  }
  drawChart(new CanvasPainter(ctx), args.built, series, {
    w,
    h,
    theme,
    domain: args.domain,
    hidden: args.hidden,
    legend: true,
  });
  const blob = await new Promise<Blob | null>((resolve) =>
    c.toBlob(resolve, "image/png"),
  );
  if (!blob) throw new Error(tr("chart.couldntGeneratePNG"));
  return blob;
}

function svgText(
  args: ExportArgs,
  bg: Background,
  w: number,
  h: number,
): string {
  const { theme, fill, series } = render(args, bg, w);
  const p = new SvgPainter();
  drawChart(p, args.built, series, {
    w,
    h,
    theme,
    domain: args.domain,
    hidden: args.hidden,
    legend: true,
  });
  return p.document(w, h, fill);
}

async function blobBase64(blob: Blob): Promise<string> {
  const url = await new Promise<string>((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => resolve(String(r.result));
    r.onerror = () => reject(new Error(tr("er.couldntReadImage")));
    r.readAsDataURL(blob);
  });
  return url.slice(url.indexOf(",") + 1);
}

function ExportMenu({ name, args }: { name: string; args: ExportArgs | null }) {
  const [bg, setBg] = useState<Background>(readBg);
  const [note, setNote] = useState<{ text: string; error?: boolean } | null>(
    null,
  );
  const [busy, setBusy] = useState(false);
  const noteTimer = useRef(0);
  const flash = (text: string, error = false) => {
    setNote({ text, error });
    window.clearTimeout(noteTimer.current);
    noteTimer.current = window.setTimeout(() => setNote(null), 3000);
  };
  const pickBg = (b: Background) => {
    setBg(b);
    try {
      localStorage.setItem(BG_KEY, b);
    } catch {
      // Not remembered.
    }
  };
  // The picture is the size of the chart on screen (at least 640 × 400).
  const size = () => {
    const s = args?.size();
    return { w: Math.max(640, s?.w ?? 0), h: Math.max(400, s?.h ?? 0) };
  };
  const run = async (kind: "png" | "svg" | "copy") => {
    if (!args || busy) return;
    setBusy(true);
    try {
      const { w, h } = size();
      if (kind === "copy") {
        const blob = pngBlob(args, bg, w, h);
        // The promise form keeps the click's user activation while the PNG is made.
        await navigator.clipboard.write([
          new ClipboardItem({ "image/png": blob }),
        ]);
        flash(tr("chart.copiedImage"));
        return;
      }
      const safe = name.replace(/[/\\:*?"<>|]+/g, "_") || "chart";
      const path = await saveDialog({
        title: tr("chart.exportChart"),
        defaultPath: `${safe}.${kind}`,
        filters: [
          kind === "png"
            ? { name: tr("er.pngImage"), extensions: ["png"] }
            : { name: tr("er.svgImageFormat"), extensions: ["svg"] },
        ],
      });
      if (!path) return;
      if (kind === "png")
        await api.erExportSave(path, {
          base64: await blobBase64(await pngBlob(args, bg, w, h)),
        });
      else await api.erExportSave(path, { text: svgText(args, bg, w, h) });
      flash(tr("chart.exported", { fileName: basename(path) }));
    } catch (e) {
      flash(e instanceof Error ? e.message : toDbError(e).message, true);
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="relative flex items-center">
      {/* A small toast under the button: the toolbar keeps its layout. */}
      {note && (
        <span
          role="status"
          className={cn(
            "absolute top-full right-0 z-20 mt-1 max-w-[320px] truncate rounded-md border border-border bg-popover px-2 py-1 text-[11.5px] whitespace-nowrap shadow-md",
            note.error ? "text-destructive" : "text-foreground",
          )}
        >
          {note.text}
        </span>
      )}
      <Pop
        label={
          <span className="flex items-center gap-1">
            <ImageDown className="size-3.5" />
            {tr("transfer.exportVerb")}</span>
        }
        title={tr("chart.exportPNGSVGCopyImage")}
        align="right"
      >
        <button
          data-close
          disabled={!args}
          onClick={() => void run("png")}
          className="flex w-full items-center rounded-[5px] px-2 py-1 text-left text-[12.5px] hover:bg-hover disabled:opacity-50"
        >
          {tr("chart.exportPng")}</button>
        <button
          data-close
          disabled={!args}
          onClick={() => void run("svg")}
          className="flex w-full items-center rounded-[5px] px-2 py-1 text-left text-[12.5px] hover:bg-hover disabled:opacity-50"
        >
          {tr("er.exportSVG")}</button>
        <button
          data-close
          disabled={!args}
          onClick={() => void run("copy")}
          className="flex w-full items-center gap-1.5 rounded-[5px] px-2 py-1 text-left text-[12.5px] hover:bg-hover disabled:opacity-50"
        >
          <Copy className="size-3.5" />
          {tr("chart.copyImage")}</button>
        <div className="mx-1 my-1 h-px bg-border" />
        <div className="px-2 pt-0.5 pb-0.5 text-[10.5px] text-faint-foreground">
          {tr("chart.background")}</div>
        {(Object.keys(BG_LABELS) as Background[]).map((b) => (
          <CheckItem key={b} checked={bg === b} onClick={() => pickBg(b)}>
            {BG_LABELS[b]}
          </CheckItem>
        ))}
      </Pop>
    </div>
  );
}
