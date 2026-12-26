// Charts of real driver output. `cargo test --test chart_values` (src-tauri) runs the queries on
// SQLite, and with the test environment variables on PostgreSQL, MySQL and MongoDB, and writes
// the results to src-tauri/target/chart-fixtures/. Databases without a file are skipped.
import { existsSync, readFileSync } from "node:fs";
import path from "node:path";

import { describe, expect, it } from "vitest";

import { docsToGrid } from "@/lib/ejson";
import type { QueryResult } from "@/lib/types";

import { autoSpec, build, classify, EMPTY_SPEC } from "./data";

const DIR = path.resolve(import.meta.dirname, "../../../src-tauri/target/chart-fixtures");
const load = (name: string) => {
  const file = path.join(DIR, `${name}.json`);
  return existsSync(file) ? JSON.parse(readFileSync(file, "utf8")) : null;
};

for (const db of ["sqlite", "postgres", "mysql"]) {
  const f = load(db) as { raw: QueryResult; byDay: QueryResult; byCity: QueryResult } | null;
  describe.skipIf(!f)(`${db} results`, () => {
    it("reads the column types", () => {
      const roles = Object.fromEntries(classify(f!.raw).map((c) => [c.name, c.role]));
      expect(roles).toMatchObject({ day: "time", at: "time", at_tz: "time", amount: "number", qty: "number", ratio: "number", city: "category" });
      const amount = classify(f!.raw).find((c) => c.name === "amount")!;
      expect(amount.fmt.decimals).toBe(2);
    });

    it("picks a line for time + numbers, bars for city + number", () => {
      expect(autoSpec(f!.byDay, classify(f!.byDay)).spec).toMatchObject({ type: "line", x: "day", y: ["total"] });
      expect(autoSpec(f!.byCity, classify(f!.byCity)).spec).toMatchObject({ type: "bar", x: "city", y: ["total"] });
    });

    it("sums the raw rows per day like GROUP BY does", () => {
      const cols = classify(f!.raw);
      const { built } = build(f!.raw, cols, { ...EMPTY_SPEC, type: "bar", x: "day", y: ["amount"], bucket: "day" });
      const sums = Array.from(built!.series[0].ys);
      const expected = f!.byDay.rows.map((r) => Number(r[1]));
      expect(sums.map((v) => Math.round(v * 100))).toEqual(expected.map((v) => Math.round(v * 100)));
      expect(built!.agg).toBe("sum");
    });

    it("buckets timestamps (with and without zone) by hour and by week", () => {
      const cols = classify(f!.raw);
      for (const x of ["at", "at_tz"]) {
        const byHour = build(f!.raw, cols, { ...EMPTY_SPEC, type: "line", x, y: [], bucket: "hour" }).built!;
        expect(byHour.series[0].ys.reduce((a, b) => a + b, 0)).toBe(60);
        const byWeek = build(f!.raw, cols, { ...EMPTY_SPEC, type: "bar", x, y: ["qty"], bucket: "week" }).built!;
        expect(byWeek.categories!.length).toBeGreaterThanOrEqual(2);
        expect(byWeek.categories!.length).toBeLessThanOrEqual(4);
      }
    });
  });
}

const mongo = load("mongodb") as { find: string[]; group: string[] } | null;
describe.skipIf(!mongo)("mongodb results", () => {
  it("dates and decimals from Extended JSON chart as times and numbers", () => {
    const g = docsToGrid(mongo!.find).result;
    const roles = Object.fromEntries(classify(g).map((c) => [c.name, c.role]));
    expect(roles).toMatchObject({ at: "time", amount: "number", qty: "number", big: "number", ratio: "number", city: "category" });
    expect(autoSpec(g, classify(g)).spec).toMatchObject({ type: "line", x: "at" });
    const agg = docsToGrid(mongo!.group).result;
    const spec = autoSpec(agg, classify(agg)).spec!;
    expect(spec).toMatchObject({ type: "bar", x: "_id", y: ["total"] });
    const { built } = build(agg, classify(agg), { ...spec, y: ["n"] });
    expect(Array.from(built!.series[0].ys).reduce((a, b) => a + b, 0)).toBe(60);
  });
});
