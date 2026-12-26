import { describe, expect, it } from "vitest";

import { DIFFERENT, ONLY_SOURCE, ONLY_TARGET } from "./dataDiff";
import { canonFor, diffResults, matchColumns } from "./resultDiff";
import type { Cell, ColumnMeta, ValueKind } from "./types";

const col = (name: string, kind: ValueKind = "text"): ColumnMeta => ({ name, typeName: kind, kind });
const side = (columns: ColumnMeta[], rows: Cell[][]) => ({ columns, rows });

describe("canonFor", () => {
  it("numbers exactly, booleans, JSON, timestamps; NULL is not ''", () => {
    const n = canonFor("number", "number");
    expect(n("1.50")).toBe(n("1.5"));
    expect(n("007")).toBe("7");
    expect(n("-0.0")).toBe("0");
    expect(n("1e3")).toBe("1000");
    expect(n("12345678901234567890.10")).toBe("12345678901234567890.1");
    expect(n("0.1")).not.toBe(n("0.10000000000000001"));
    const b = canonFor("bool", "number");
    expect(b("t")).toBe(b("1"));
    expect(b("false")).toBe(b("0"));
    const j = canonFor("json", "json");
    expect(j('{"b": 1, "a": [1, 2]}')).toBe(j('{"a":[1,2],"b":1}'));
    const d = canonFor("temporal", "temporal");
    expect(d("2024-01-02T03:04:05")).toBe(d("2024-01-02 03:04:05"));
    const t = canonFor("text", "text");
    expect(t(null)).not.toBe(t(""));
    expect(t("A")).not.toBe(t("a"));
  });
});

describe("matchColumns", () => {
  it("pairs by name, exact then case-insensitive, and lists the rest", () => {
    const r = matchColumns([col("id"), col("Name"), col("x")], [col("name"), col("ID"), col("id"), col("y")]);
    expect(r.pairs).toEqual([
      [0, 2],
      [1, 0],
    ]);
    expect(r.onlyA).toEqual(["x"]);
    expect(r.onlyB).toEqual(["ID", "y"]);
  });
});

describe("diffResults", () => {
  const cols = [col("id", "number"), col("name"), col("price", "number")];

  it("by key: added, deleted, changed rows and the changed cells", async () => {
    const a = side(cols, [
      ["1", "apple", "1.50"],
      ["2", "pear", "2"],
      ["3", "plum", "3"],
    ]);
    const b = side([col("id", "number"), col("price", "number"), col("name"), col("extra")], [
      ["1", "1.5", "apple", "x"],
      ["3", "3.25", "plum", "x"],
      ["4", "4", "kiwi", "x"],
    ]);
    const d = await diffResults(a, b, ["id"]);
    expect(d.counts).toEqual({ same: 1, onlyA: 1, onlyB: 1, changed: 1 });
    expect(d.onlyB).toEqual(["extra"]);
    expect(d.columns.map((c) => [c.name, c.key])).toEqual([
      ["id", true],
      ["name", false],
      ["price", false],
    ]);
    expect(d.rows.map((r) => [r.kind, r.src, r.tgt, r.cols])).toEqual([
      [ONLY_SOURCE, ["2", "pear", "2"], null, []],
      [DIFFERENT, ["3", "plum", "3"], ["3", "plum", "3.25"], [2]],
      [ONLY_TARGET, null, ["4", "kiwi", "4"], []],
    ]);
  });

  it("whole rows: duplicates are counted", async () => {
    const two = [col("a"), col("b")];
    const a = side(two, [
      ["x", "1"],
      ["x", "1"],
      ["y", null],
    ]);
    const b = side(two, [
      ["x", "1"],
      ["y", ""],
      ["z", "9"],
      ["z", "9"],
    ]);
    const d = await diffResults(a, b, []);
    expect(d.counts).toEqual({ same: 1, onlyA: 2, onlyB: 3, changed: 0 });
    expect(d.rows.filter((r) => r.kind === ONLY_SOURCE).map((r) => r.src)).toEqual([
      ["x", "1"],
      ["y", null],
    ]);
  });

  it("duplicate keys pair up in order", async () => {
    const a = side(cols, [
      ["1", "a", "1"],
      ["1", "b", "1"],
    ]);
    const b = side(cols, [
      ["1", "a", "1"],
      ["1", "c", "1"],
      ["1", "d", "1"],
    ]);
    const d = await diffResults(a, b, ["id"]);
    expect(d.duplicateKeys).toBe(1);
    expect(d.counts).toEqual({ same: 1, onlyA: 0, onlyB: 1, changed: 1 });
  });

  it("100k vs 100k rows in well under a second, yielding to the UI", async () => {
    const N = 100_000;
    const wide = [col("id", "number"), col("name"), col("qty", "number"), col("price", "number"), col("at", "temporal")];
    const mk = (i: number, p: string): Cell[] => [String(i), `name ${i}`, String(i % 50), p, "2024-05-01 10:00:00"];
    const a = side(wide, Array.from({ length: N }, (_, i) => mk(i, `${i}.50`)));
    // 1% changed, 0.5% deleted (shifted ids at the end), the rest equal in another order.
    const brows = Array.from({ length: N }, (_, i) => mk(i < N - 500 ? i : i + N, i % 100 === 0 ? `${i}.75` : `${i}.5`)).reverse();
    const b = side(wide, brows);
    let yields = 0;
    const keyed = await diffResults(a, b, ["id"], { cancelled: () => (yields++, false) });
    expect(keyed.counts.changed).toBe(995);
    expect(keyed.counts.onlyA).toBe(500);
    expect(keyed.counts.onlyB).toBe(500);
    expect(yields).toBeGreaterThan(0);
    const whole = await diffResults(a, b, []);
    expect(whole.counts.same).toBe(N - 500 - 995);
    console.log(
      `result compare 100k vs 100k (5 columns): by key ${keyed.elapsedMs.toFixed(0)} ms, whole rows ${whole.elapsedMs.toFixed(0)} ms`,
    );
    expect(keyed.elapsedMs).toBeLessThan(1000);
    expect(whole.elapsedMs).toBeLessThan(1000);
  });
});
