// Chart data: which columns can go where, the chart picked when the view opens, and the series
// drawn from a result (aggregation, time buckets, grouping, top N + "其他", LTTB sampling).
// Pure functions over a QueryResult; the canvas / SVG drawing is in components/chart.
import type { Cell, QueryResult } from "@/lib/types";

import { DAY, formatNumber, formatTime, HOUR, MINUTE, type NumFormat, parseNumber, parseTime, timeZoneOf, type TimeUnit, WEEK } from "./format";
import { locale, tr } from "@/i18n";

export type ChartType = "line" | "area" | "bar" | "hbar" | "scatter" | "pie";
export type Agg = "auto" | "none" | "sum" | "avg" | "count" | "min" | "max";
export type Bucket = "auto" | "none" | "minute" | "hour" | "day" | "week" | "month";

/** What the user picked (saved with favorites). Columns by name. */
export interface ChartSpec {
  type: ChartType;
  x: string | null;
  /** Value columns; empty = count rows. */
  y: string[];
  /** One series per value of this column. */
  group: string | null;
  agg: Agg;
  bucket: Bucket;
  /** Bars / areas on top of each other instead of side by side / overlapping. */
  stacked: boolean;
  /** Y axis starts at 0 (bars always do). */
  yZero: boolean;
  yLog: boolean;
  /** Categories / groups kept before the rest fold into "其他"; 0 = default. */
  topN: number;
  /** Series turned off in the legend (by key). */
  hidden: string[];
}

/** The view of one result: table or chart, and the chart's settings (`null` = picked automatically). */
export interface ChartState {
  show: boolean;
  spec: ChartSpec | null;
}

export const CHART_TYPES: { type: ChartType; label: string }[] = [
  { type: "line", get label() { return tr("chart.line"); } },
  { type: "area", get label() { return tr("chart.area"); } },
  { type: "bar", get label() { return tr("chart.column"); } },
  { type: "hbar", get label() { return tr("chart.bar"); } },
  { type: "scatter", get label() { return tr("chart.scatter"); } },
  { type: "pie", get label() { return tr("chart.pie"); } },
];

export const AGG_LABELS: Record<Exclude<Agg, "auto">, string> = {
  get none() { return tr("chart.none"); },
  get sum() { return tr("mongo.sum"); },
  get avg() { return tr("mongo.average"); },
  get count() { return tr("mongo.count"); },
  get min() { return tr("chart.min"); },
  get max() { return tr("chart.max"); },
};

export const BUCKET_LABELS: Record<Exclude<Bucket, "auto">, string> = {
  get none() { return tr("chart.noBuckets"); },
  get minute() { return tr("chart.minute"); },
  get hour() { return tr("chart.hour"); },
  get day() { return tr("chart.day"); },
  get week() { return tr("chart.week"); },
  get month() { return tr("chart.month"); },
};

const groupCollator = () => new Intl.Collator(locale(), { numeric: true });

/** Series shown at most; more groups fold into "其他" (categorical colours stay distinct). */
export const MAX_SERIES = 8;
/** Line / area points per series before LTTB sampling. */
export const SAMPLE_ABOVE = 4000;
/** Bars of a time / number X (no "其他" there); more are cut. */
const MAX_ORDERED_BARS = 500;
export const otherLabel = () => tr("chart.other");
const NULL_LABEL = "(NULL)";

// ---- Columns ----------------------------------------------------------------------------------

export type Role = "time" | "number" | "category" | "none";

export interface ColInfo {
  index: number;
  name: string;
  typeName: string;
  role: Role;
  /** Looks like a key (`id`, `user_id`, `userId`): not picked as a value automatically. */
  id: boolean;
  fmt: NumFormat;
  /** Time column whose values are all midnight. */
  dateOnly: boolean;
}

const SAMPLE = 64;
const INT_TYPE = /int|serial|long|year|bit\b/i;
const FLOAT_TYPE = /float|double|real/i;
const ID_NAME = /^(?:id|_id|rowid|oid)$|_id$|[a-z]Id$/;

function cellStr(c: Cell | undefined): string | null {
  if (c === null || c === undefined || typeof c !== "string") return null;
  return c;
}

/** Roles and number formats of a result's columns, from the driver's types and a sample. */
export function classify(result: QueryResult): ColInfo[] {
  const rows = result.rows;
  // Sample from the start and spread over the rest.
  const picks: number[] = [];
  const n = rows.length;
  for (let i = 0; i < Math.min(n, SAMPLE / 2); i++) picks.push(i);
  if (n > SAMPLE / 2) for (let k = 0; k < SAMPLE / 2; k++) picks.push(Math.floor(SAMPLE / 2 + ((n - SAMPLE / 2 - 1) * k) / (SAMPLE / 2 - 1 || 1)));
  return result.columns.map((col, index) => {
    const vals: string[] = [];
    for (const r of picks) {
      const s = cellStr(rows[r]?.[index]);
      if (s !== null) vals.push(s);
    }
    let role: Role;
    if (col.kind === "binary" || col.kind === "json") role = "none";
    else if (col.kind === "bool") role = "category";
    else if (vals.length === 0) role = col.kind === "number" ? "number" : col.kind === "temporal" ? "time" : "category";
    else if (col.kind === "number" || col.kind === "text" || col.kind === "other" || col.kind === "temporal") {
      const allNum = col.kind !== "temporal" && vals.every((v) => Number.isFinite(parseNumber(v)));
      const allTime = !allNum && vals.every((v) => v.includes("-") && Number.isFinite(parseTime(v)));
      role = allNum ? "number" : allTime ? "time" : "category";
      // `number` columns that hold e.g. NaN / Infinity text stay numbers.
      if (col.kind === "number" && role === "category") role = "number";
    } else role = "category";

    let fmt: NumFormat = { decimals: null, max: 4 };
    if (role === "number") {
      const scale = /(?:numeric|decimal|number)\s*\(\s*\d+\s*,\s*(\d+)\s*\)/i.exec(col.typeName);
      let sampleDec = 0;
      let allInt = true;
      for (const v of vals) {
        const dot = v.indexOf(".");
        if (dot >= 0 && !/e/i.test(v)) {
          sampleDec = Math.max(sampleDec, v.length - dot - 1);
          if (!/^-?\d*\.0*$/.test(v)) allInt = false;
        } else if (/e/i.test(v)) allInt = false;
      }
      if (scale) fmt = { decimals: Math.min(10, +scale[1]), max: 10 };
      else if (INT_TYPE.test(col.typeName) && !FLOAT_TYPE.test(col.typeName)) fmt = { decimals: 0, max: 0 };
      else if (/numeric|decimal|money/i.test(col.typeName) && vals.length > 0) {
        // PostgreSQL / MySQL send DECIMAL with its scale: the sample shows it.
        fmt = allInt && sampleDec === 0 ? { decimals: 0, max: 0 } : { decimals: Math.min(sampleDec, 6), max: 6 };
      } else if (allInt && vals.length > 0 && !FLOAT_TYPE.test(col.typeName)) fmt = { decimals: 0, max: 0 };
      else fmt = { decimals: null, max: Math.max(2, Math.min(4, sampleDec)) };
    }
    const dateOnly =
      role === "time" && vals.length > 0 && vals.every((v) => {
        const t = parseTime(v);
        return Number.isFinite(t) && t % DAY === 0;
      });
    return {
      index,
      name: col.name,
      typeName: col.typeName,
      role,
      id: role === "number" && ID_NAME.test(col.name),
      fmt,
      dateOnly,
    };
  });
}

// ---- Parsed columns (cached per rows array) ----------------------------------------------------

const parsedCache = new WeakMap<Cell[][], Map<string, Float64Array | string[]>>();

function cached<T extends Float64Array | string[]>(rows: Cell[][], key: string, make: () => T): T {
  let m = parsedCache.get(rows);
  if (!m) {
    m = new Map();
    parsedCache.set(rows, m);
  }
  let v = m.get(key) as T | undefined;
  if (!v) {
    v = make();
    m.set(key, v);
  }
  return v;
}

export function numberColumn(rows: Cell[][], index: number): Float64Array {
  return cached(rows, `n${index}`, () => {
    const out = new Float64Array(rows.length);
    for (let i = 0; i < rows.length; i++) {
      const s = cellStr(rows[i][index]);
      out[i] = s === null ? NaN : parseNumber(s);
    }
    return out;
  });
}

export function timeColumn(rows: Cell[][], index: number): Float64Array {
  return cached(rows, `t${index}`, () => {
    const out = new Float64Array(rows.length);
    // Zoned values are shown at the offset of the column's first value (see parseTime).
    let zone: number | undefined;
    let first = true;
    for (let i = 0; i < rows.length; i++) {
      const s = cellStr(rows[i][index]);
      if (s !== null && first) {
        first = false;
        zone = timeZoneOf(s) ?? undefined;
      }
      out[i] = s === null ? NaN : parseTime(s, zone);
    }
    return out;
  });
}

export function labelColumn(rows: Cell[][], index: number): string[] {
  return cached(rows, `l${index}`, () => {
    const out = new Array<string>(rows.length);
    for (let i = 0; i < rows.length; i++) {
      const c = rows[i][index];
      out[i] = c === null || c === undefined ? NULL_LABEL : typeof c === "string" ? c : tr("chart.bytes", { len: c.blob.len });
    }
    return out;
  });
}

// ---- Time buckets -----------------------------------------------------------------------------

export function bucketStart(ms: number, b: Exclude<Bucket, "auto" | "none">): number {
  switch (b) {
    case "minute":
      return Math.floor(ms / MINUTE) * MINUTE;
    case "hour":
      return Math.floor(ms / HOUR) * HOUR;
    case "day":
      return Math.floor(ms / DAY) * DAY;
    case "week": {
      // Monday 00:00 (1970-01-01 was a Thursday).
      const day = Math.floor(ms / DAY);
      return (day - ((day + 3) % 7 + 7) % 7) * DAY;
    }
    case "month": {
      const d = new Date(ms);
      return Date.UTC(d.getUTCFullYear(), d.getUTCMonth(), 1);
    }
  }
}

const BUCKET_MS: [Exclude<Bucket, "auto" | "none">, number][] = [
  ["minute", MINUTE],
  ["hour", HOUR],
  ["day", DAY],
  ["week", WEEK],
  ["month", 30 * DAY],
];

/** The finest bucket giving at most `max` buckets over the column's range. */
function pickBucket(t: Float64Array, max: number): Exclude<Bucket, "auto"> {
  let lo = Infinity;
  let hi = -Infinity;
  for (let i = 0; i < t.length; i++) {
    const v = t[i];
    if (v < lo) lo = v;
    if (v > hi) hi = v;
  }
  if (!(hi > lo)) return "none";
  for (const [b, ms] of BUCKET_MS) if ((hi - lo) / ms <= max) return b;
  return "month";
}

function bucketUnit(b: Exclude<Bucket, "auto">, col: ColInfo): TimeUnit | "auto" {
  if (b === "none") return col.dateOnly ? "day" : "auto";
  return b;
}

// ---- Picking a chart --------------------------------------------------------------------------

export const EMPTY_SPEC: ChartSpec = {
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

/**
 * The chart shown when the view opens: time + number → line, category + number → bar, two
 * numbers → scatter; a category or time alone → row counts. `hint` (and no spec) when nothing
 * sensible can be drawn.
 */
export function autoSpec(result: QueryResult, cols: ColInfo[]): { spec: ChartSpec | null; hint: string | null } {
  if (result.rows.length === 0) return { spec: null, hint: tr("chart.noRowsSoNothingChart") };
  const usable = cols.filter((c) => c.role !== "none");
  const time = usable.find((c) => c.role === "time");
  const values = usable.filter((c) => c.role === "number" && !c.id);
  const numbers = usable.filter((c) => c.role === "number");
  const cats = usable.filter((c) => c.role === "category");
  const spec = (s: Partial<ChartSpec>): { spec: ChartSpec; hint: null } => ({ spec: { ...EMPTY_SPEC, ...s }, hint: null });
  if (time && values.length > 0) {
    // Time repeats next to a small category (day, region, amount): one line per category value.
    const y = sameScale(result.rows, values);
    const group = y.length === 1 && repeats(result.rows, time.index) ? cats.find((c) => fewValues(result.rows, c.index, MAX_SERIES)) : undefined;
    return spec({ type: "line", x: time.name, y, group: group?.name ?? null });
  }
  if (cats.length > 0 && values.length > 0) {
    // The first category with more than one value, else the first.
    const x = cats.find((c) => distinctAtMost(result.rows, c.index, 2) === false) ?? cats[0];
    return spec({ type: "bar", x: x.name, y: sameScale(result.rows, values) });
  }
  if (numbers.length >= 2) {
    const x = numbers.find((c) => c.id) ?? numbers[0];
    const y = numbers.find((c) => c !== x)!;
    return spec({ type: "scatter", x: x.name, y: [y.name], yZero: false });
  }
  if (time) return spec({ type: "line", x: time.name, y: [], agg: "count" });
  if (cats.length > 0) return spec({ type: "bar", x: cats[0].name, y: [], agg: "count" });
  if (numbers.length === 1) {
    const n = numbers[0].name;
    return {
      spec: null,
      hint: tr("chart.theresOnlyOneNumericColumn", { n }),
    };
  }
  return { spec: null, hint: tr("chart.resultHasNoColumnsChart") };
}

/**
 * Value columns drawn by default: the first, plus up to three more of a similar size (within
 * 10×). One axis only, so a column far smaller would lie flat along the bottom; it can still be
 * picked by hand.
 */
function sameScale(rows: Cell[][], values: ColInfo[]): string[] {
  const peak = (c: ColInfo) => {
    const v = numberColumn(rows, c.index);
    let m = 0;
    for (let i = 0; i < v.length; i++) if (Math.abs(v[i]) > m) m = Math.abs(v[i]);
    return m;
  };
  const first = peak(values[0]);
  const out = [values[0].name];
  for (const c of values.slice(1)) {
    if (out.length >= 4) break;
    const p = peak(c);
    if (first === 0 || p === 0 ? first === p : Math.max(p / first, first / p) <= 10) out.push(c.name);
  }
  return out;
}

/** Whether a value repeats in the first rows. */
function repeats(rows: Cell[][], index: number): boolean {
  const seen = new Set<unknown>();
  for (let i = 0; i < Math.min(rows.length, 2000); i++) {
    const v = rows[i][index];
    if (seen.has(v)) return true;
    seen.add(v);
  }
  return false;
}

/** Between 2 and `max` distinct values in the first rows. */
function fewValues(rows: Cell[][], index: number, max: number): boolean {
  const seen = new Set<unknown>();
  for (let i = 0; i < Math.min(rows.length, 2000); i++) {
    seen.add(rows[i][index]);
    if (seen.size > max) return false;
  }
  return seen.size >= 2;
}

/** `false` when the column has more than `n` distinct values in the first rows. */
function distinctAtMost(rows: Cell[][], index: number, n: number): boolean {
  const seen = new Set<unknown>();
  for (let i = 0; i < Math.min(rows.length, 500); i++) {
    seen.add(rows[i][index]);
    if (seen.size >= n) return false;
  }
  return true;
}

/** The saved spec when its columns are still there, otherwise the automatic one. */
export function resolveSpec(result: QueryResult, cols: ColInfo[], saved: ChartSpec | null): { spec: ChartSpec | null; hint: string | null; auto: boolean } {
  if (saved) {
    const names = new Set(cols.filter((c) => c.role !== "none").map((c) => c.name));
    const ok = (saved.x === null || names.has(saved.x)) && saved.y.every((y) => names.has(y)) && (saved.group === null || names.has(saved.group));
    if (ok && saved.x !== null) return { spec: { ...EMPTY_SPEC, ...saved }, hint: null, auto: false };
  }
  return { ...autoSpec(result, cols), auto: true };
}

/** Why a chart type cannot show the spec's data; null when it can. */
export function typeBlocked(type: ChartType, spec: ChartSpec, cols: ColInfo[]): string | null {
  const x = cols.find((c) => c.name === spec.x);
  if (type === "pie") {
    if (spec.y.length > 1 || spec.group) return tr("chart.pieChartShowsOnlyOne");
    if (x && x.role === "number") return tr("chart.pieChartsXAxisMust");
  }
  if (type === "scatter") {
    if (x && x.role === "category") return tr("chart.scatterChartsXAxisMust");
    if (spec.y.length === 0) return tr("chart.scatterChartNeedsNumericColumn");
  }
  return null;
}

// ---- Building series --------------------------------------------------------------------------

export interface Series {
  key: string;
  name: string;
  /** Colour slot; stays with the series when others are hidden. -1 = "其他" (gray). */
  color: number;
  /** X positions: wall-clock ms, numbers, or category indexes. */
  xs: Float64Array;
  ys: Float64Array;
  /** Stacked charts: the series' bottom (ys is the top). */
  base?: Float64Array;
  /** Rows behind each point (tooltips). */
  counts?: Float64Array;
}

export interface Built {
  spec: ChartSpec;
  /** How X is laid out: a continuous time / number axis, or one slot per category. */
  xRole: "time" | "number" | "category";
  categories: string[] | null;
  /** The last category is the "other" bucket the rest folded into (not a value named so). */
  otherCategory?: boolean;
  series: Series[];
  agg: Exclude<Agg, "auto">;
  bucket: Exclude<Bucket, "auto">;
  xCol: ColInfo;
  yFmt: NumFormat;
  /** Tooltip / label text of an X value. */
  xLabel: (x: number) => string;
  /** Explanations shown under the chart (sampling, "其他", skipped rows). */
  notes: string[];
  /** Points before sampling (for zooming in on the full data). */
  full: Series[] | null;
  /** Largest series length before sampling. */
  points: number;
}

interface Acc {
  sum: number;
  n: number;
  min: number;
  max: number;
}

const newAcc = (): Acc => ({ sum: 0, n: 0, min: Infinity, max: -Infinity });
function add(a: Acc, v: number) {
  a.sum += v;
  a.n += 1;
  if (v < a.min) a.min = v;
  if (v > a.max) a.max = v;
}
function merge(a: Acc, b: Acc) {
  a.sum += b.sum;
  a.n += b.n;
  if (b.min < a.min) a.min = b.min;
  if (b.max > a.max) a.max = b.max;
}
function value(a: Acc, agg: Exclude<Agg, "auto">): number {
  switch (agg) {
    case "count":
      return a.n;
    case "avg":
      return a.sum / a.n;
    case "min":
      return a.min;
    case "max":
      return a.max;
    default:
      return a.sum;
  }
}

/** Default N of top-N: pie slices / bars. A pie has a colour per slice, so at most eight. */
export function defaultTopN(type: ChartType): number {
  return type === "pie" ? MAX_SERIES : 30;
}

/** Most categories kept before "其他" (pie slices never reuse a colour). */
export function maxTopN(type: ChartType): number {
  return type === "pie" ? MAX_SERIES : 50;
}

/** Builds the series of `spec` over `result`; `hint` instead when it cannot be drawn. */
export function build(result: QueryResult, cols: ColInfo[], spec: ChartSpec, opts: { sampleTo?: number } = {}): { built: Built | null; hint: string | null } {
  const rows = result.rows;
  const xCol = cols.find((c) => c.name === spec.x && c.role !== "none");
  if (!xCol) return { built: null, hint: tr("chart.chooseColumnXAxis") };
  const yCols = spec.y.map((n) => cols.find((c) => c.name === n && c.role !== "none")).filter((c): c is ColInfo => !!c);
  const yNums = yCols.filter((c) => c.role === "number");
  const nonNumeric = yCols.filter((c) => c.role !== "number");
  const groupCol = spec.group ? cols.find((c) => c.name === spec.group && c.role !== "none") ?? null : null;
  const notes: string[] = [];
  if (nonNumeric.length > 0) notes.push(tr("chart.isntNumericSoOnlyCounting", { nonNumeric: nonNumeric.map((c) => c.name).join(tr("common.listSep")) }));
  const blocked = typeBlocked(spec.type, spec, cols);
  if (blocked) return { built: null, hint: tr("chart.tryAnotherChartTypeChange", { blocked }) };
  if (rows.length === 0) return { built: null, hint: tr("chart.noRowsSoNothingChart") };

  // Pie, bars: one slot per X value. Line / area / scatter: X on a continuous axis unless it is text.
  const slots = spec.type === "bar" || spec.type === "hbar" || spec.type === "pie" || xCol.role === "category";
  let agg: Exclude<Agg, "auto">;
  const yUsed = yNums.length > 0 ? yNums : [];
  const xTimeRaw = xCol.role === "time" ? timeColumn(rows, xCol.index) : null;
  let bucket: Exclude<Bucket, "auto"> = "none";
  if (xTimeRaw) {
    if (spec.bucket !== "auto") bucket = spec.bucket;
    else if (slots) bucket = pickBucket(xTimeRaw, 60);
    else if (yUsed.length === 0 || spec.agg === "count") bucket = pickBucket(xTimeRaw, 300);
  }
  // X values per row (time bucketed); category labels for text X.
  let xNum: Float64Array | null = null;
  if (xTimeRaw) {
    if (bucket === "none") xNum = xTimeRaw;
    else {
      const b = bucket;
      xNum = new Float64Array(xTimeRaw.length);
      for (let i = 0; i < xTimeRaw.length; i++) xNum[i] = Number.isNaN(xTimeRaw[i]) ? NaN : bucketStart(xTimeRaw[i], b);
    }
  } else if (xCol.role === "number") xNum = numberColumn(rows, xCol.index);
  const xText = xCol.role === "category" ? labelColumn(rows, xCol.index) : null;

  const yVals = yUsed.map((c) => numberColumn(rows, c.index));
  const groups = groupCol ? labelColumn(rows, groupCol.index) : null;
  const unit = bucketUnit(bucket, xCol);
  const xLabelOf = (x: number): string =>
    xCol.role === "time" ? formatTime(x, unit) : formatNumber(x, xCol.fmt);

  // Series keys: value column × group value.
  const countOnly = yUsed.length === 0 || spec.agg === "count";
  const valueNames = countOnly && yUsed.length === 0 ? [tr("explain.rowsHeader")] : yUsed.map((c) => c.name);
  const groupOrder: string[] = [];
  let groupOf: Int32Array | null = null;
  if (groups) {
    const idx = new Map<string, number>();
    groupOf = new Int32Array(rows.length);
    for (let i = 0; i < rows.length; i++) {
      let g = idx.get(groups[i]);
      if (g === undefined) {
        g = groupOrder.length;
        idx.set(groups[i], g);
        groupOrder.push(groups[i]);
      }
      groupOf[i] = g;
    }
    // Groups in sorted order, so each value keeps its colour when the rows come back reordered.
    const order = groupCollator();
    const sorted = groupOrder.map((_, i) => i).sort((a, b) => order.compare(groupOrder[a], groupOrder[b]));
    const rank = new Int32Array(sorted.length);
    sorted.forEach((g, k) => (rank[g] = k));
    for (let i = 0; i < rows.length; i++) groupOf[i] = rank[groupOf[i]];
    groupOrder.splice(0, groupOrder.length, ...sorted.map((g) => groupOrder[g]));
  }
  const nGroups = groups ? groupOrder.length : 1;
  const maxGroups = Math.max(1, Math.floor(MAX_SERIES / valueNames.length));
  // Groups beyond what fits fold into "其他" (by total of the first value column, or rows).
  let groupMap: Int32Array | null = null;
  let groupNames = groups ? groupOrder : [""];
  if (groups && groupOf && nGroups > maxGroups) {
    const totals = new Float64Array(nGroups);
    const v0 = yVals[0];
    for (let i = 0; i < rows.length; i++) totals[groupOf[i]] += v0 ? Math.abs(v0[i]) || 0 : 1;
    const order = Array.from({ length: nGroups }, (_, i) => i).sort((a, b) => totals[b] - totals[a]);
    const keep = new Set(order.slice(0, maxGroups - 1));
    groupMap = new Int32Array(nGroups);
    const kept = groupOrder.map((_, i) => i).filter((i) => keep.has(i));
    kept.forEach((g, k) => (groupMap![g] = k));
    for (let g = 0; g < nGroups; g++) if (!keep.has(g)) groupMap[g] = kept.length;
    groupNames = [...kept.map((g) => groupOrder[g]), otherLabel()];
    notes.push(tr("chart.tooManyGroupsOnlyFirst", { keptCount: kept.length, otherCount: nGroups - kept.length, OTHER: otherLabel() }));
  }
  const nG = groupNames.length;
  const nSeries = nG * valueNames.length;
  const seriesIndex = (row: number, v: number) => (groupOf ? (groupMap ? groupMap[groupOf[row]] : groupOf[row]) : 0) * valueNames.length + v;
  const seriesMeta = Array.from({ length: nSeries }, (_, s) => {
    const g = Math.floor(s / valueNames.length);
    const v = s % valueNames.length;
    const gName = groupNames[g];
    const name = groups ? (valueNames.length > 1 ? `${gName} · ${valueNames[v]}` : gName) : valueNames[v];
    return { key: `${groups ? gName : ""}\u0001${valueNames[v]}`, name, other: groups !== null && !!groupMap && g === nG - 1 };
  });

  let skipped = 0;
  const built = (s: Omit<Built, "spec" | "xCol" | "yFmt" | "notes" | "bucket">): Built => ({
    ...s,
    spec,
    xCol,
    bucket,
    yFmt: countOnly ? { decimals: 0, max: 0 } : (s.agg === "avg" ? { decimals: null, max: Math.max(2, yUsed[0]?.fmt.max ?? 2) } : (yUsed[0]?.fmt ?? { decimals: null, max: 4 })),
    notes,
  });
  const colorFor = (s: number) => (seriesMeta[s].other ? -1 : s % MAX_SERIES);

  if (slots) {
    // ---- One slot per X value ----
    const catIndex = new Map<string | number, number>();
    const catKeys: (string | number)[] = [];
    const rowCat = new Int32Array(rows.length);
    for (let i = 0; i < rows.length; i++) {
      let key: string | number;
      if (xText) key = xText[i];
      else {
        const v = xNum![i];
        if (Number.isNaN(v)) {
          rowCat[i] = -1;
          continue;
        }
        key = v;
      }
      let c = catIndex.get(key);
      if (c === undefined) {
        c = catKeys.length;
        catIndex.set(key, c);
        catKeys.push(key);
      }
      rowCat[i] = c;
    }
    const nCat = catKeys.length;
    const accs: Acc[][] = Array.from({ length: nSeries }, () => Array.from({ length: nCat }, newAcc));
    let dup = false;
    const seenRow = new Uint8Array(nCat * nSeries);
    for (let i = 0; i < rows.length; i++) {
      const c = rowCat[i];
      if (c < 0) {
        skipped++;
        continue;
      }
      for (let v = 0; v < valueNames.length; v++) {
        const s = seriesIndex(i, v);
        if (countOnly) {
          if (yVals[v] && Number.isNaN(yVals[v][i])) continue;
          add(accs[s][c], 1);
        } else {
          const y = yVals[v][i];
          if (Number.isNaN(y)) {
            skipped++;
            continue;
          }
          add(accs[s][c], y);
        }
        const k = c * nSeries + s;
        if (seenRow[k]) dup = true;
        seenRow[k] = 1;
      }
    }
    agg = countOnly ? "count" : spec.agg === "auto" ? (dup ? "sum" : "none") : spec.agg;
    if (agg === "none" && dup) notes.push(tr("chart.xHasDuplicateValuesWithout"));
    const aggUsed: Exclude<Agg, "auto"> = agg === "none" ? "sum" : agg;
    // Order: time / number X ascending; text X as the rows came (keeps ORDER BY).
    // X values whose rows had no usable value draw nothing: leave them out.
    let order = Array.from({ length: nCat }, (_, i) => i).filter((c) => accs.some((a) => a[c].n > 0));
    if (!xText) order.sort((a, b) => (catKeys[a] as number) - (catKeys[b] as number));
    const topN = Math.min(maxTopN(spec.type), spec.topN > 0 ? spec.topN : defaultTopN(spec.type));
    let otherAcc: Acc[] | null = null;
    const present = order.length;
    if (xText && present > topN) {
      const total = new Float64Array(nCat);
      for (let s = 0; s < nSeries; s++) for (let c = 0; c < nCat; c++) if (accs[s][c].n) total[c] += Math.abs(value(accs[s][c], aggUsed));
      const byTotal = order.slice().sort((a, b) => total[b] - total[a]);
      const keep = new Set(byTotal.slice(0, topN));
      otherAcc = Array.from({ length: nSeries }, newAcc);
      for (const c of order) if (!keep.has(c)) for (let s = 0; s < nSeries; s++) merge(otherAcc[s], accs[s][c]);
      order = order.filter((c) => keep.has(c));
      notes.push(tr("chart.tooManyCategoriesOnlyTop", { topN, otherCount: present - topN, OTHER: otherLabel() }));
    } else if (!xText && present > MAX_ORDERED_BARS) {
      notes.push(tr("chart.xValuesTooManyOnly", { present: formatNumber(present), MAX_ORDERED_BARS, bucketNote: xCol.role === "time" ? tr("chart.tryCoarserBucket") : "" }));
      order = order.slice(0, MAX_ORDERED_BARS);
    }
    const categories = order.map((c) => {
      const k = catKeys[c];
      return typeof k === "number" ? xLabelOf(k) : k;
    });
    if (otherAcc) categories.push(otherLabel());
    const nOut = categories.length;
    const series: Series[] = [];
    for (let s = 0; s < nSeries; s++) {
      const xs = new Float64Array(nOut);
      const ys = new Float64Array(nOut);
      const counts = new Float64Array(nOut);
      order.forEach((c, j) => {
        xs[j] = j;
        const a = accs[s][c];
        ys[j] = a.n ? value(a, aggUsed) : NaN;
        counts[j] = a.n;
      });
      if (otherAcc) {
        xs[nOut - 1] = nOut - 1;
        ys[nOut - 1] = otherAcc[s].n ? value(otherAcc[s], aggUsed) : NaN;
        counts[nOut - 1] = otherAcc[s].n;
      }
      series.push({ key: seriesMeta[s].key, name: seriesMeta[s].name, color: colorFor(s), xs, ys, counts });
    }
    if (spec.type === "pie") {
      const ys = series[0].ys;
      let neg = 0;
      for (let i = 0; i < ys.length; i++) if (ys[i] < 0) neg++;
      if (neg) notes.push(tr("chart.negativeValuesCantGoPie", { neg }));
    }
    if (skipped) notes.push(tr("chart.valuesEmptyNotNumbersWerent", { skipped: formatNumber(skipped) }));
    if (spec.stacked && (spec.type === "bar" || spec.type === "hbar" || spec.type === "area")) stack(series, spec.hidden);
    return {
      built: built({ xRole: "category", categories, otherCategory: !!otherAcc, series, agg, xLabel: (x) => categories[Math.round(x)] ?? "", full: null, points: nOut }),
      hint: null,
    };
  }

  // ---- Continuous X: points per series ----
  const perSeries: Map<number, Acc>[] = Array.from({ length: nSeries }, () => new Map());
  let dup = false;
  for (let i = 0; i < rows.length; i++) {
    const x = xNum![i];
    if (Number.isNaN(x)) {
      skipped++;
      continue;
    }
    for (let v = 0; v < valueNames.length; v++) {
      const y = countOnly ? (yVals[v] && Number.isNaN(yVals[v][i]) ? NaN : 1) : yVals[v][i];
      if (Number.isNaN(y)) {
        if (!countOnly) skipped++;
        continue;
      }
      const m = perSeries[seriesIndex(i, v)];
      let a = m.get(x);
      if (a === undefined) {
        a = newAcc();
        m.set(x, a);
      } else dup = true;
      add(a, y);
    }
  }
  agg = countOnly ? "count" : spec.agg === "auto" ? (dup && spec.type !== "scatter" ? "sum" : "none") : spec.agg;
  let full: Series[] = [];
  for (let s = 0; s < nSeries; s++) {
    let xs: Float64Array;
    let ys: Float64Array;
    if (agg === "none" && dup) {
      // Every row its own point, sorted by X.
      const idx: number[] = [];
      const v = s % valueNames.length;
      for (let i = 0; i < rows.length; i++) {
        if (seriesIndex(i, v) !== s || Number.isNaN(xNum![i])) continue;
        const y = countOnly ? 1 : yVals[v][i];
        if (!Number.isNaN(y)) idx.push(i);
      }
      idx.sort((a, b) => xNum![a] - xNum![b]);
      xs = new Float64Array(idx.length);
      ys = new Float64Array(idx.length);
      idx.forEach((r, j) => {
        xs[j] = xNum![r];
        ys[j] = countOnly ? 1 : yVals[v][r];
      });
    } else {
      const m = perSeries[s];
      xs = Float64Array.from(m.keys()).sort();
      ys = new Float64Array(xs.length);
      for (let j = 0; j < xs.length; j++) ys[j] = value(m.get(xs[j])!, agg === "none" ? "sum" : agg);
    }
    full.push({ key: seriesMeta[s].key, name: seriesMeta[s].name, color: colorFor(s), xs, ys });
  }
  if (skipped) notes.push(tr("chart.rowsHaveEmptyNonNumeric", { skipped: formatNumber(skipped) }));
  if (spec.stacked && spec.type === "area") {
    full = align(full);
    stack(full, spec.hidden);
  }
  const points = full.reduce((n, s) => Math.max(n, s.xs.length), 0);
  const target = opts.sampleTo ?? 2000;
  let series = full;
  let sampled = false;
  if (spec.type !== "scatter" && points > SAMPLE_ABOVE) {
    series = sampleAll(full, target);
    sampled = true;
    notes.unshift(tr("chart.sampledHasPointsEachLine", { line: full.length > 1 ? tr("chart.longestLine") : tr("chart.thisLine"), points: formatNumber(points), target: formatNumber(target) }));
  }
  return {
    built: built({ xRole: xCol.role === "time" ? "time" : "number", categories: null, series, agg, xLabel: xLabelOf, full: sampled ? full : null, points }),
    hint: null,
  };
}

/** Puts series on a shared X (missing points = 0), for stacking areas. */
function align(series: Series[]): Series[] {
  const all = new Set<number>();
  for (const s of series) for (const x of s.xs) all.add(x);
  const xs = Float64Array.from(all).sort();
  const at = new Map<number, number>();
  xs.forEach((x, i) => at.set(x, i));
  return series.map((s) => {
    const ys = new Float64Array(xs.length);
    for (let i = 0; i < s.xs.length; i++) ys[at.get(s.xs[i])!] = s.ys[i];
    return { ...s, xs, ys };
  });
}

/** Stacks visible series on top of each other: positives up, negatives down. */
export function stack(series: Series[], hidden: string[]) {
  const n = series[0]?.ys.length ?? 0;
  const pos = new Float64Array(n);
  const neg = new Float64Array(n);
  for (const s of series) {
    if (hidden.includes(s.key)) continue;
    const base = new Float64Array(n);
    const top = new Float64Array(n);
    for (let i = 0; i < n; i++) {
      const v = s.ys[i];
      if (Number.isNaN(v)) {
        base[i] = NaN;
        top[i] = NaN;
      } else if (v >= 0) {
        base[i] = pos[i];
        top[i] = pos[i] + v;
        pos[i] = top[i];
      } else {
        base[i] = neg[i];
        top[i] = neg[i] + v;
        neg[i] = top[i];
      }
    }
    s.base = base;
    // Keep the raw values for tooltips.
    (s as Series & { raw?: Float64Array }).raw = s.ys;
    s.ys = top;
  }
}

/** Raw (unstacked) value of a point. */
export function rawValue(s: Series, i: number): number {
  const raw = (s as Series & { raw?: Float64Array }).raw;
  return raw ? raw[i] : s.ys[i];
}

// ---- Sampling ---------------------------------------------------------------------------------

/**
 * Largest-Triangle-Three-Buckets: `target` indexes of the points that keep the line's shape.
 * The series' smallest and largest Y are always kept.
 */
export function lttb(xs: Float64Array, ys: Float64Array, target: number, from = 0, to = xs.length): number[] {
  const n = to - from;
  if (target >= n || target < 3) return Array.from({ length: n }, (_, i) => from + i);
  const out: number[] = [from];
  const every = (n - 2) / (target - 2);
  let a = from;
  for (let i = 0; i < target - 2; i++) {
    // Average of the next bucket.
    let avgStart = from + Math.floor((i + 1) * every) + 1;
    let avgEnd = from + Math.floor((i + 2) * every) + 1;
    if (avgEnd > to) avgEnd = to;
    let ax = 0;
    let ay = 0;
    let cnt = 0;
    for (; avgStart < avgEnd; avgStart++) {
      const y = ys[avgStart];
      if (Number.isNaN(y)) continue;
      ax += xs[avgStart];
      ay += y;
      cnt++;
    }
    if (cnt) {
      ax /= cnt;
      ay /= cnt;
    }
    const start = from + Math.floor(i * every) + 1;
    const end = from + Math.floor((i + 1) * every) + 1;
    const px = xs[a];
    const py = ys[a];
    let best = -1;
    let pick = start;
    for (let j = start; j < end; j++) {
      const area = Math.abs((px - ax) * (ys[j] - py) - (px - xs[j]) * (ay - py));
      if (area > best) {
        best = area;
        pick = j;
      }
    }
    out.push(pick);
    a = pick;
  }
  out.push(to - 1);
  // Extremes.
  let lo = from;
  let hi = from;
  for (let i = from; i < to; i++) {
    if (ys[i] < ys[lo]) lo = i;
    if (ys[i] > ys[hi]) hi = i;
  }
  for (const e of [lo, hi]) {
    let l = 0;
    let r = out.length;
    while (l < r) {
      const m = (l + r) >> 1;
      if (out[m] < e) l = m + 1;
      else r = m;
    }
    if (out[l] !== e) out.splice(l, 0, e);
  }
  return out;
}

function pickIdx(s: Series, idx: number[]): Series {
  const xs = new Float64Array(idx.length);
  const ys = new Float64Array(idx.length);
  const base = s.base ? new Float64Array(idx.length) : undefined;
  const raw = (s as Series & { raw?: Float64Array }).raw;
  const rawOut = raw ? new Float64Array(idx.length) : undefined;
  idx.forEach((i, j) => {
    xs[j] = s.xs[i];
    ys[j] = s.ys[i];
    if (base) base[j] = s.base![i];
    if (rawOut) rawOut[j] = raw![i];
  });
  const out: Series & { raw?: Float64Array } = { ...s, xs, ys, base };
  if (rawOut) out.raw = rawOut;
  return out;
}

/** First index with xs[i] >= x. */
export function lowerBound(xs: Float64Array, x: number): number {
  let l = 0;
  let r = xs.length;
  while (l < r) {
    const m = (l + r) >> 1;
    if (xs[m] < x) l = m + 1;
    else r = m;
  }
  return l;
}

function sampleAll(series: Series[], target: number, from?: number, to?: number): Series[] {
  // Stacked series share X: sample the top one and use the same points for all.
  if (series.length > 1 && series[0].base) {
    const top = series[series.length - 1];
    const lo = from === undefined ? 0 : Math.max(0, lowerBound(top.xs, from) - 1);
    const hi = to === undefined ? top.xs.length : Math.min(top.xs.length, lowerBound(top.xs, to) + 1);
    const idx = lttb(top.xs, top.ys, target, lo, hi);
    return series.map((s) => pickIdx(s, idx));
  }
  return series.map((s) => {
    const lo = from === undefined ? 0 : Math.max(0, lowerBound(s.xs, from) - 1);
    const hi = to === undefined ? s.xs.length : Math.min(s.xs.length, lowerBound(s.xs, to) + 1);
    if (hi - lo <= target && lo === 0 && hi === s.xs.length) return s;
    return pickIdx(s, lttb(s.xs, s.ys, target, lo, hi));
  });
}

/** The series to draw for an X range (zoomed in): sampled again from the full points. */
export function visibleSeries(b: Built, domain: [number, number] | null, target: number): Series[] {
  if (!b.full) return b.series;
  if (!domain) return b.series;
  return sampleAll(b.full, target, domain[0], domain[1]);
}

/** Text of a value in tooltips. */
export function formatValue(b: Built, v: number): string {
  if (Number.isNaN(v)) return "—";
  return formatNumber(v, b.yFmt);
}

/** The aggregation shown in the settings: "自动（求和）" when auto. */
export function aggLabel(spec: ChartSpec, b: Built | null): string {
  if (spec.agg !== "auto") return AGG_LABELS[spec.agg];
  return b ? tr("chart.auto", { AGG_LABELS: AGG_LABELS[b.agg] }) : tr("tabs.auto");
}

export function bucketLabel(spec: ChartSpec, b: Built | null): string {
  if (spec.bucket !== "auto") return BUCKET_LABELS[spec.bucket];
  return b ? tr("chart.autoBucket", { BUCKET_LABELS: BUCKET_LABELS[b.bucket] }) : tr("tabs.auto");
}
