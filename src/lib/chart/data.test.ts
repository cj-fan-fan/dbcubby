import { describe, expect, it } from "vitest";

import type { Cell, ColumnMeta, QueryResult } from "@/lib/types";

import { autoSpec, bucketStart, build, classify, EMPTY_SPEC, lttb, otherLabel, resolveSpec, type ChartSpec, typeBlocked, visibleSeries } from "./data";
import { formatNumber, formatTick, niceTicks, parseNumber, parseTime, timeTicks, timeZoneOf } from "./format";

function result(columns: [string, ColumnMeta["kind"], string?][], rows: Cell[][]): QueryResult {
  return {
    columns: columns.map(([name, kind, typeName]) => ({ name, kind, typeName: typeName ?? "" })),
    rows,
    hasMore: false,
    rowsAffected: null,
    isQuery: true,
    elapsedMs: 0,
  };
}

const spec = (s: Partial<ChartSpec>): ChartSpec => ({ ...EMPTY_SPEC, ...s });

describe("parsing", () => {
  it("reads dates and date-times as wall clock", () => {
    expect(parseTime("2024-03-05")).toBe(Date.UTC(2024, 2, 5));
    expect(parseTime("2024-03-05 12:30:15")).toBe(Date.UTC(2024, 2, 5, 12, 30, 15));
    expect(parseTime("2024-03-05T12:30:15.250")).toBe(Date.UTC(2024, 2, 5, 12, 30, 15, 250));
    expect(parseTime("2024-13-05")).toBeNaN();
    expect(parseTime("12:30:00")).toBeNaN();
    expect(parseTime("hello")).toBeNaN();
    // With a zone: the clock as written, or the same instant at another offset.
    expect(parseTime("2024-03-05 12:00:00+08")).toBe(Date.UTC(2024, 2, 5, 12));
    expect(parseTime("2024-03-05T04:00:00Z", 8 * 60)).toBe(Date.UTC(2024, 2, 5, 12));
    expect(parseTime("2024-03-05T12:00:00+08:00", 0)).toBe(Date.UTC(2024, 2, 5, 4));
    expect(timeZoneOf("2024-03-05T12:00:00-03:30")).toBe(-210);
    expect(timeZoneOf("2024-03-05 12:00:00")).toBeNull();
  });

  it("puts a column's zoned values at its first offset: no repeated hour at a DST change", () => {
    // Sydney summer time ends 2027-04-04 03:00 (+11 → +10): the grid shows +11 then +10.
    const r = result(
      [["at", "temporal", "timestamptz"], ["n", "number", "int4"]],
      [["2027-04-04 01:30:00+11", "1"], ["2027-04-04 02:30:00+11", "1"], ["2027-04-04 02:30:00+10", "1"], ["2027-04-04 03:30:00+10", "1"]],
    );
    const { built } = build(r, classify(r), spec({ type: "line", x: "at", y: ["n"], bucket: "none" }));
    expect(new Set(built!.series[0].xs).size).toBe(4);
    expect(built!.agg).not.toBe("sum");
  });

  it("reads numbers strictly", () => {
    expect(parseNumber("12.5")).toBe(12.5);
    expect(parseNumber("-3")).toBe(-3);
    expect(parseNumber("1e3")).toBe(1000);
    expect(parseNumber("")).toBeNaN();
    expect(parseNumber(" ")).toBeNaN();
    expect(parseNumber("0x10")).toBeNaN();
    expect(parseNumber("abc")).toBeNaN();
    expect(parseNumber("12abc")).toBeNaN();
  });

  it("formats numbers by the column and ticks by the step", () => {
    expect(formatNumber(1234567.891, { decimals: 2, max: 2 })).toBe("1,234,567.89");
    expect(formatNumber(1234567, { decimals: 0, max: 0 })).toBe("1,234,567");
    expect(formatNumber(0.123456, { decimals: null, max: 4 })).toBe("0.1235");
    expect(formatTick(2500, 500, 5000)).toBe("2,500");
    expect(formatTick(0.25, 0.05, 1)).toBe("0.25");
    expect(formatTick(1_500_000, 500_000, 3_000_000)).toBe("150万");
    expect(formatTick(300_000_000, 100_000_000, 500_000_000)).toBe("3亿");
    const { ticks, step } = niceTicks(0, 97, 5);
    expect(step).toBe(20);
    expect(ticks).toEqual([0, 20, 40, 60, 80]);
  });

  it("puts time ticks on calendar boundaries", () => {
    const days = timeTicks(Date.UTC(2024, 0, 1), Date.UTC(2024, 0, 10), 5);
    expect(days.every((t) => t.at % 86_400_000 === 0)).toBe(true);
    const months = timeTicks(Date.UTC(2023, 10, 15), Date.UTC(2024, 5, 1), 6);
    expect(months.map((t) => t.label)).toContain("2024");
    expect(months.every((t) => new Date(t.at).getUTCDate() === 1)).toBe(true);
    // Ten weeks in eight ticks: every other Monday, not just two month starts.
    const weeks = timeTicks(Date.UTC(2026, 8, 1), Date.UTC(2026, 10, 10), 8);
    expect(weeks.length).toBeGreaterThanOrEqual(4);
    expect(weeks.every((t) => new Date(t.at).getUTCDay() === 1)).toBe(true);
  });

  it("buckets to minute / hour / day / Monday / month", () => {
    const t = Date.UTC(2024, 2, 7, 13, 47, 31); // a Thursday
    expect(bucketStart(t, "minute")).toBe(Date.UTC(2024, 2, 7, 13, 47));
    expect(bucketStart(t, "hour")).toBe(Date.UTC(2024, 2, 7, 13));
    expect(bucketStart(t, "day")).toBe(Date.UTC(2024, 2, 7));
    expect(bucketStart(t, "week")).toBe(Date.UTC(2024, 2, 4));
    expect(bucketStart(Date.UTC(2024, 2, 4), "week")).toBe(Date.UTC(2024, 2, 4));
    expect(bucketStart(t, "month")).toBe(Date.UTC(2024, 2, 1));
  });
});

describe("columns and the automatic chart", () => {
  it("classifies by type and by the values", () => {
    const r = result(
      [
        ["id", "number", "int8"],
        ["day", "text", "TEXT"],
        ["amount", "number", "numeric"],
        ["city", "text"],
        ["doc", "json"],
      ],
      [
        ["1", "2024-01-01", "10.50", "北京", "{}"],
        ["2", "2024-01-02", "3.25", "上海", "{}"],
      ],
    );
    const cols = classify(r);
    expect(cols.map((c) => c.role)).toEqual(["number", "time", "number", "category", "none"]);
    expect(cols[0].id).toBe(true);
    expect(cols[0].fmt.decimals).toBe(0);
    expect(cols[2].fmt.decimals).toBe(2);
    expect(cols[1].dateOnly).toBe(true);
  });

  it("time + number → line, category + number → bar, two numbers → scatter", () => {
    const line = result([["day", "temporal"], ["n", "number"]], [["2024-01-01", "1"], ["2024-01-02", "2"]]);
    expect(autoSpec(line, classify(line)).spec).toMatchObject({ type: "line", x: "day", y: ["n"] });
    const bar = result([["city", "text"], ["n", "number"]], [["a", "1"], ["b", "2"]]);
    expect(autoSpec(bar, classify(bar)).spec).toMatchObject({ type: "bar", x: "city", y: ["n"] });
    const sc = result([["w", "number", "float8"], ["h", "number", "float8"]], [["1.5", "2"], ["2.5", "3"]]);
    expect(autoSpec(sc, classify(sc)).spec).toMatchObject({ type: "scatter", x: "w", y: ["h"] });
    // A key column and one value: the key goes on X.
    const idv = result([["id", "number", "int4"], ["amount", "number", "numeric"]], [["1", "2.00"], ["2", "3.00"]]);
    expect(autoSpec(idv, classify(idv)).spec).toMatchObject({ type: "scatter", x: "id", y: ["amount"] });
  });

  it("draws extra value columns by default only when they are of a similar size", () => {
    const r = result(
      [["day", "temporal"], ["amount", "number", "numeric"], ["cost", "number", "numeric"], ["qty", "number", "int4"]],
      [["2024-01-01", "30000", "9000", "300"], ["2024-01-02", "28000", "8000", "250"]],
    );
    expect(autoSpec(r, classify(r)).spec).toMatchObject({ type: "line", y: ["amount", "cost"] });
  });

  it("draws a line per value of a small category when the time repeats", () => {
    const rows: Cell[][] = [];
    for (const d of ["2024-01-01", "2024-01-02"]) for (const r of ["北", "南", "东"]) rows.push([d, r, "1"]);
    const r = result([["day", "temporal"], ["region", "text"], ["amount", "number", "numeric"]], rows);
    expect(autoSpec(r, classify(r)).spec).toMatchObject({ type: "line", x: "day", y: ["amount"], group: "region" });
    // One row per day: nothing to split.
    const once = result([["day", "temporal"], ["region", "text"], ["amount", "number", "numeric"]], [["2024-01-01", "北", "1"], ["2024-01-02", "南", "2"]]);
    expect(autoSpec(once, classify(once)).spec).toMatchObject({ group: null });
  });

  it("keys are not values; a lone category is counted", () => {
    const r = result([["created", "temporal"], ["user_id", "number", "int4"]], [["2024-01-01 10:00:00", "1"], ["2024-01-01 11:00:00", "2"]]);
    expect(autoSpec(r, classify(r)).spec).toMatchObject({ type: "line", x: "created", y: [], agg: "count" });
    const c = result([["status", "text"]], [["paid"], ["open"], ["paid"]]);
    expect(autoSpec(c, classify(c)).spec).toMatchObject({ type: "bar", x: "status", y: [], agg: "count" });
  });

  it("explains what is missing instead of drawing nonsense", () => {
    const one = result([["amount", "number"]], [["1"], ["2"]]);
    const a = autoSpec(one, classify(one));
    expect(a.spec).toBeNull();
    expect(a.hint).toContain("缺一列作 X 轴");
    const bin = result([["b", "binary"]], [[{ blob: { len: 1, hex: "00" } }]]);
    expect(autoSpec(bin, classify(bin)).hint).toContain("没有能画图的列");
    const empty = result([["a", "text"], ["n", "number"]], []);
    expect(autoSpec(empty, classify(empty)).hint).toContain("没有行");
  });

  it("keeps a saved spec only while its columns exist", () => {
    const r = result([["city", "text"], ["n", "number"]], [["a", "1"]]);
    const cols = classify(r);
    const saved = spec({ type: "hbar", x: "city", y: ["n"] });
    expect(resolveSpec(r, cols, saved)).toMatchObject({ auto: false, spec: { type: "hbar" } });
    expect(resolveSpec(r, cols, spec({ type: "line", x: "gone", y: ["n"] }))).toMatchObject({ auto: true, spec: { type: "bar" } });
  });

  it("pie needs one value series over categories", () => {
    const r = result([["city", "text"], ["a", "number"], ["b", "number"]], [["x", "1", "2"]]);
    const cols = classify(r);
    expect(typeBlocked("pie", spec({ x: "city", y: ["a"] }), cols)).toBeNull();
    expect(typeBlocked("pie", spec({ x: "city", y: ["a", "b"] }), cols)).toContain("一列数值");
    expect(typeBlocked("scatter", spec({ x: "city", y: ["a"] }), cols)).toContain("X 轴要是数值");
  });
});

describe("building series", () => {
  const sales = result(
    [
      ["day", "temporal", "date"],
      ["city", "text"],
      ["amount", "number", "numeric"],
    ],
    [
      ["2024-01-01", "北京", "10.00"],
      ["2024-01-01", "上海", "5.00"],
      ["2024-01-02", "北京", "7.50"],
      ["2024-01-08", "上海", null],
      ["2024-01-09", "上海", "2.50"],
    ],
  );
  const cols = classify(sales);

  it("sums duplicate X by default and counts when there is no value", () => {
    const { built } = build(sales, cols, spec({ type: "line", x: "day", y: ["amount"] }));
    expect(built!.agg).toBe("sum");
    expect(Array.from(built!.series[0].ys)).toEqual([15, 7.5, 2.5]);
    expect(built!.notes.some((n) => n.includes("1 行"))).toBe(true);
    const counted = build(sales, cols, spec({ type: "bar", x: "city", y: [] })).built!;
    expect(counted.agg).toBe("count");
    expect(counted.categories).toEqual(["北京", "上海"]);
    expect(Array.from(counted.series[0].ys)).toEqual([2, 3]);
  });

  it("aggregates with avg / min / max / count", () => {
    const by = (agg: ChartSpec["agg"]) => Array.from(build(sales, cols, spec({ type: "bar", x: "city", y: ["amount"], agg })).built!.series[0].ys);
    expect(by("avg")).toEqual([8.75, 3.75]);
    expect(by("min")).toEqual([7.5, 2.5]);
    expect(by("max")).toEqual([10, 5]);
    expect(by("count")).toEqual([2, 2]);
  });

  it("buckets time by week and groups by a column", () => {
    const { built } = build(sales, cols, spec({ type: "line", x: "day", y: ["amount"], group: "city", bucket: "week" }));
    expect(built!.bucket).toBe("week");
    const names = built!.series.map((s) => s.name);
    expect(names).toEqual(["北京", "上海"]);
    const bj = built!.series[0];
    expect(Array.from(bj.xs)).toEqual([Date.UTC(2024, 0, 1)]);
    expect(Array.from(bj.ys)).toEqual([17.5]);
    const sh = built!.series[1];
    expect(Array.from(sh.xs)).toEqual([Date.UTC(2024, 0, 1), Date.UTC(2024, 0, 8)]);
    expect(Array.from(sh.ys)).toEqual([5, 2.5]);
    expect(built!.xLabel(Date.UTC(2024, 0, 8))).toContain("2024-01-08");
  });

  it("keeps groups in a fixed order whatever order the rows come in", () => {
    const flipped = { ...sales, rows: [...sales.rows].reverse() };
    const names = (r: QueryResult) => build(r, classify(r), spec({ type: "line", x: "day", y: ["amount"], group: "city" })).built!.series.map((s) => s.name);
    expect(names(flipped)).toEqual(names(sales));
  });

  it("time X in bars gets a bucket automatically", () => {
    const { built } = build(sales, cols, spec({ type: "bar", x: "day", y: ["amount"] }));
    expect(built!.bucket).toBe("day");
    expect(built!.categories).toEqual(["2024-01-01", "2024-01-02", "2024-01-09"]);
  });

  it("folds categories past top N into 其他 and says how many", () => {
    const rows: Cell[][] = [];
    for (let i = 0; i < 40; i++) rows.push([`c${i}`, String(i + 1)]);
    const r = result([["c", "text"], ["v", "number", "int4"]], rows);
    const { built } = build(r, classify(r), spec({ type: "bar", x: "c", y: ["v"] }));
    expect(built!.categories!.length).toBe(31);
    expect(built!.categories!.at(-1)).toBe(otherLabel());
    expect(built!.otherCategory).toBe(true);
    // The biggest 30 are kept (c10…c39), the 10 smallest (1…10) sum to 55.
    expect(built!.series[0].ys.at(-1)).toBe(55);
    expect(built!.notes.join()).toContain("其余 10 个合并成“其他”");
    const pie = build(r, classify(r), spec({ type: "pie", x: "c", y: ["v"] })).built!;
    // A pie keeps eight slices (one colour each) + 其他, even when asked for more.
    expect(pie.categories!.length).toBe(9);
    const asked = build(r, classify(r), spec({ type: "pie", x: "c", y: ["v"], topN: 20 })).built!;
    expect(asked.categories!.length).toBe(9);
  });

  it("tells the folded bucket from a value that happens to be named 其他 / Other", () => {
    for (const name of [otherLabel(), "Other"]) {
      const r = result([["c", "text"], ["v", "number", "int4"]], [["a", "1"], ["b", "2"], [name, "1"]]);
      const pie = build(r, classify(r), spec({ type: "pie", x: "c", y: ["v"] })).built!;
      expect(pie.categories!.at(-1)).toBe(name);
      expect(pie.otherCategory).toBe(false);
    }
  });

  it("folds groups past eight series", () => {
    const rows: Cell[][] = [];
    for (let g = 0; g < 12; g++) for (let x = 0; x < 3; x++) rows.push([String(x), `g${g}`, String(g + 1)]);
    const r = result([["x", "number", "int4"], ["g", "text"], ["v", "number", "int4"]], rows);
    const { built } = build(r, classify(r), spec({ type: "line", x: "x", y: ["v"], group: "g" }));
    expect(built!.series.length).toBe(8);
    expect(built!.series.at(-1)!.name).toBe(otherLabel());
    expect(built!.series.at(-1)!.color).toBe(-1);
    // g0…g4 (1+2+3+4+5) fold together at each x.
    expect(Array.from(built!.series.at(-1)!.ys)).toEqual([15, 15, 15]);
  });

  it("stacks bars with each series' base", () => {
    const r = result([["c", "text"], ["a", "number", "int4"], ["b", "number", "int4"]], [["x", "1", "2"], ["y", "3", "4"]]);
    const { built } = build(r, classify(r), spec({ type: "bar", x: "c", y: ["a", "b"], stacked: true }));
    const [a, b] = built!.series;
    expect(Array.from(a.base!)).toEqual([0, 0]);
    expect(Array.from(b.base!)).toEqual([1, 3]);
    expect(Array.from(b.ys)).toEqual([3, 7]);
  });

  it("samples long lines with LTTB and keeps the extremes", () => {
    const n = 100_000;
    const rows: Cell[][] = new Array(n);
    for (let i = 0; i < n; i++) rows[i] = [String(i), String(Math.sin(i / 500) * 100 + (i === 77_777 ? 5000 : 0) - (i === 12_345 ? 4000 : 0))];
    const r = result([["t", "number", "int4"], ["v", "number", "float8"]], rows);
    const t0 = performance.now();
    const { built } = build(r, classify(r), spec({ type: "line", x: "t", y: ["v"], yZero: false }));
    const ms = performance.now() - t0;
    expect(built!.points).toBe(n);
    expect(built!.full).not.toBeNull();
    const s = built!.series[0];
    expect(s.xs.length).toBeLessThan(2100);
    expect(Array.from(s.xs)).toContain(77_777);
    expect(Array.from(s.xs)).toContain(12_345);
    expect(built!.notes[0]).toContain("已抽样");
    // 100k rows in well under the 300 ms budget (this machine; CI may be slower).
    expect(ms).toBeLessThan(1000);
    // Zoomed in: re-sampled from the full points in the range.
    const z = visibleSeries(built!, [1000, 1500], 2000)[0];
    expect(z.xs[0]).toBeLessThanOrEqual(1000);
    expect(z.xs.at(-1)).toBeGreaterThanOrEqual(1500);
    expect(z.xs.length).toBeLessThanOrEqual(503);
  });

  it("lttb keeps first, last and the shape", () => {
    const xs = Float64Array.from({ length: 1000 }, (_, i) => i);
    const ys = Float64Array.from({ length: 1000 }, (_, i) => (i === 500 ? 100 : 0));
    const idx = lttb(xs, ys, 20);
    expect(idx[0]).toBe(0);
    expect(idx.at(-1)).toBe(999);
    expect(idx).toContain(500);
    expect(idx.length).toBeLessThanOrEqual(22);
  });

  it("reports why a chart type does not fit", () => {
    const { built, hint } = build(sales, cols, spec({ type: "pie", x: "city", y: ["amount"], group: "day" }));
    expect(built).toBeNull();
    expect(hint).toContain("饼图");
  });
});
