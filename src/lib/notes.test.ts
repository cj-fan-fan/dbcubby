import { describe, expect, it } from "vitest";

import {
  agoText,
  BriefIndex,
  columnSummary,
  coverage,
  enumHints,
  unlabeledValues,
  firstLines,
  percent,
  proposalDiff,
  ratioText,
  searchBrief,
  matchSnippet,
  lineDiff,
  type TableFacts,
  valueDraft,
} from "./notes";

const facts: TableFacts = {
  name: "orders",
  kind: "table",
  sampled: 300,
  collectedAt: 1,
  columns: [
    { name: "status", dataType: "int", sensitive: false, sampled: 300, enumLike: true, top: [
      { value: "1", ratio: 0.5 },
      { value: "2", ratio: 0.3 },
      { value: "3", ratio: 0.2 },
    ] },
    { name: "state", dataType: "text", sensitive: false, sampled: 300, enumLike: true, top: [{ value: "paid", ratio: 1 }] },
    { name: "phone", dataType: "text", sensitive: true, sampled: 0 },
    { name: "amount", dataType: "int", sensitive: false, sampled: 300, min: "1", max: "9" },
  ],
};

describe("notes helpers", () => {
  it("first lines skip blanks and cut", () => {
    expect(firstLines("\n订单\n\n不含退款\n第三行")).toBe("订单\n不含退款");
    expect(firstLines("x".repeat(200), 2, 10)).toBe(`${"x".repeat(9)}…`);
    expect(firstLines(undefined)).toBe("");
  });

  it("column summary", () => {
    expect(columnSummary({ name: "status", meaning: "订单状态", values: [{ value: "1", label: "待支付" }, { value: "2", label: "已支付" }] })).toBe(
      "订单状态；1=待支付，2=已支付",
    );
    expect(columnSummary({ name: "amount", meaning: "金额", unit: "分" })).toBe("金额（分）");
    expect(columnSummary({ name: "x", unit: "秒" })).toBe("单位：秒");
  });

  it("enum hints leave out noted and sensitive columns", () => {
    expect(enumHints(facts, null).map((c) => c.name)).toEqual(["status", "state"]);
    const noted = { name: "orders", columns: [{ name: "status", values: [{ value: "1", label: "待支付" }] }] };
    // status has 1 written, 2 and 3 not: still asked for.
    expect(enumHints(facts, noted).map((c) => c.name)).toEqual(["status", "state"]);
    const all = { name: "orders", columns: [{ name: "status", values: ["1", "2", "3"].map((value) => ({ value, label: "x" })) }] };
    expect(enumHints(facts, all).map((c) => c.name)).toEqual(["state"]);
    expect(unlabeledValues(facts.columns[0], noted.columns[0])).toEqual(["2", "3"]);
    expect(enumHints(facts, null, ["STATE"]).map((c) => c.name)).toEqual(["status"]);
    expect(enumHints(null, null)).toEqual([]);
  });

  it("value draft keeps the noted values and adds the common ones", () => {
    const d = valueDraft({ name: "status", values: [{ value: "2", label: "已支付" }] }, facts.columns[0]);
    expect(d).toEqual([
      { value: "2", label: "已支付" },
      { value: "1", label: "" },
      { value: "3", label: "" },
    ]);
  });

  it("brief index finds tables, columns and value labels", () => {
    const b = new BriefIndex({
      tables: [
        { schema: "public", name: "orders", text: "订单", columns: [{ name: "status", summary: "状态", values: [["1", "待支付"]] }] },
        { schema: "sales", name: "Orders", text: "另一个" },
      ],
      terms: [{ id: "t:1", name: "GMV", definition: "成交总额" }],
    });
    expect(b.table("public", "orders")?.text).toBe("订单");
    expect(b.table("PUBLIC", "ORDERS")?.text).toBe("订单");
    expect(b.table(undefined, "orders")?.text).toBe("订单");
    expect(b.column("public", "orders", "STATUS")?.summary).toBe("状态");
    expect(b.valueLabel("public", "orders", "status", "1")).toBe("待支付");
    expect(b.valueLabel("public", "orders", "status", "9")).toBeUndefined();
    expect(searchBrief(b.brief, "成交").map((h) => h.kind)).toEqual(["term"]);
    expect(searchBrief(b.brief, "待支付").map((h) => h.kind)).toEqual([]);
    expect(searchBrief(b.brief, "状态").map((h) => h.column?.name)).toEqual(["status"]);
    expect(searchBrief(b.brief, "  ")).toEqual([]);
    expect(matchSnippet("订单状态；0=待支付，1=已支付，2=已发货，3=已完成，9=已关闭（超时未付或用户取消）", "已关闭")).toBe(
      "…已发货，3=已完成，9=已关闭（超时未付或用户取消）",
    );
    expect(matchSnippet("第一行\n  第二行", "第一")).toBe("第一行 第二行");
    const ld = lineDiff("1=普通\n2=银卡\n3=金卡", "0=已注销\n1=普通\n2=银卡\n3=金卡");
    expect(ld.old.map((l) => l.changed)).toEqual([false, false, false]);
    expect(ld.new.map((l) => l.changed)).toEqual([true, false, false, false]);
    expect(lineDiff("", "x").old).toEqual([]);
  });

  it("proposal diff lists only the proposed fields, with the current text", () => {
    const d = proposalDiff({
      fields: { meaning: "订单状态", values: [{ value: "1", label: "待支付" }], tables: ["a", "b"] },
      current: { meaning: "状态" },
    });
    expect(d).toEqual([
      { key: "meaning", label: "含义", old: "状态", new: "订单状态" },
      { key: "values", label: "值的含义", old: "", new: "1=待支付" },
      { key: "tables", label: "相关的表", old: "", new: "a、b" },
    ]);
  });

  it("coverage and formatting", () => {
    const c = coverage([
      { name: "a", kind: "table", hasText: true, notedColumns: 2, columns: 4, enumHints: 1 },
      { name: "b", kind: "table", hasText: false, notedColumns: 0, columns: 6, enumHints: 0 },
    ]);
    expect(c).toEqual({ tables: 2, described: 1, columns: 10, noted: 2, hints: 1 });
    expect(percent(1, 4)).toBe("25%");
    expect(percent(1, 0)).toBe("—");
    expect(ratioText(0.5)).toBe("50%");
    expect(ratioText(0.05)).toBe("5.0%");
    expect(ratioText(0.0001)).toBe("<0.1%");
    expect(agoText(0)).toBe("从未收集");
    expect(agoText(1000, 1000 + 3 * 3600_000)).toBe("3 小时前");
  });
});
