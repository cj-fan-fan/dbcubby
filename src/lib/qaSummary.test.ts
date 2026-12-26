import { describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { type HistoryEntry, threadOf, turnsFor } from "@/lib/qa";
import { fillSummary } from "@/lib/qaSummary";
import type { ColumnMeta } from "@/lib/types";

const col = (name: string, kind: ColumnMeta["kind"] = "number"): ColumnMeta => ({ name, typeName: "", kind });

describe("fillSummary", () => {
  it("fills one row", () => {
    expect(fillSummary("这周新增了 {new_users} 个用户", [col("new_users")], [["128"]])).toBe("这周新增了 128 个用户");
    expect(fillSummary("{NEW_USERS} new", [col("new_users")], [["1234.5"]])).toMatch(/^1,234\.5 new$/);
  });

  it("fills totals and trends over several rows", () => {
    const cols = [col("day", "temporal"), col("amount")];
    const rows = [["2026-12-01", "100"], ["2026-12-02", "150"], ["2026-12-03", "50"]];
    expect(fillSummary("{rows} 天共 {sum.amount}，最高 {max.amount}，最低 {min.amount}，平均 {avg.amount}", cols, rows)).toBe("3 天共 300，最高 150，最低 50，平均 100");
    expect(fillSummary("从 {first.day} 到 {last.day} 变化 {change.amount}（{changePct.amount}）", cols, rows)).toBe("从 2026-12-01 到 2026-12-03 变化 -50（-50%）");
  });

  it("refuses what it can't fill honestly", () => {
    // A column that isn't there.
    expect(fillSummary("{nope}", [col("a")], [["1"]])).toBeNull();
    // A one-row placeholder over several rows.
    expect(fillSummary("{a}", [col("a")], [["1"], ["2"]])).toBeNull();
    // Totals over text, or with a NULL.
    expect(fillSummary("{sum.a}", [col("a", "text")], [["x"], ["2"]])).toBeNull();
    expect(fillSummary("{sum.a}", [col("a")], [[null], ["2"]])).toBeNull();
    // Only the first rows came back: totals and counts over them would be wrong.
    expect(fillSummary("{sum.a}", [col("a")], [["1"], ["2"]], true)).toBeNull();
    expect(fillSummary("{rows} 行", [col("a")], [["1"]], true)).toBeNull();
    expect(fillSummary("最多的是 {first.a}", [col("a", "text")], [["x"], ["y"]], true)).toBe("最多的是 x");
    // No rows, an empty pattern, a brace left over.
    expect(fillSummary("{max.a}", [col("a")], [])).toBeNull();
    expect(fillSummary("  ", [col("a")], [["1"]])).toBeNull();
    expect(fillSummary("{a} }", [col("a")], [["1"]])).toBeNull();
  });

  it("cuts long text values", () => {
    const s = fillSummary("{t}", [col("t", "text")], [["x".repeat(200)]]);
    expect(s?.length).toBeLessThan(90);
  });
});

describe("follow-ups", () => {
  const e = (id: string, parent?: string): HistoryEntry => ({ id, at: 0, question: `q${id}`, assumptions: [{ text: `a${id}` }], sql: `select ${id}`, summary: "{n}", emptySummary: "", shape: "single", outcome: "ok", lang: "zh", parent });

  it("sends the chain of earlier questions, never results", () => {
    const entries = [e("1"), e("2", "1"), e("3", "2"), e("x")];
    const turns = turnsFor(entries, "3");
    expect(turns.map((t) => t.question)).toEqual(["q1", "q2", "q3"]);
    expect(Object.keys(turns[0]).sort()).toEqual(["assumptions", "question", "sql"]);
    expect(turnsFor(entries, null)).toEqual([]);
    expect(threadOf(entries, "3").map((t) => t.id)).toEqual(["1", "2", "3"]);
  });

  it("stops at 5 turns and at loops", () => {
    const many = Array.from({ length: 9 }, (_, i) => e(String(i), i ? String(i - 1) : undefined));
    expect(turnsFor(many, "8")).toHaveLength(5);
    const loop = [e("a", "b"), e("b", "a")];
    expect(turnsFor(loop, "a")).toHaveLength(2);
    expect(threadOf(loop, "a")).toHaveLength(2);
  });
});
