// 新手界面 (1.15.0): the grid's names and plain-words values are display only. Here: which columns
// get names (declared keys and virtual relations), which values are looked up (visible, distinct,
// capped, not again), and that 「按这个值筛选」, copying, pasting, editing and 复制为 work on the raw
// values — never on the text drawn in the cell. Nothing AI- or agent-related may import them.
import fs from "node:fs";
import path from "node:path";

import { describe, expect, it } from "vitest";

import type { TableLink } from "@/lib/types";

import { fkColumns, valueFilter, wantedValues } from "./noviceDisplay";

const tab = { table: { connId: "c", database: "shop", schema: "public", name: "orders" } } as unknown as Parameters<typeof fkColumns>[0];

const link = (from: string, to: string, toCol: string, virtual = false, fromName = "orders"): TableLink => ({
  from: { schema: "public", name: fromName },
  fromColumns: [from],
  to: { schema: "public", name: to },
  toColumns: [toCol],
  virtual,
  name: "fk",
});

describe("fkColumns", () => {
  const names = ["id", "customer_id", "owner_id", "note"];
  it("takes declared keys and virtual relations that start at this table, one column each", () => {
    const fks = fkColumns(tab, "postgres", [link("customer_id", "customers", "id"), link("owner_id", "users", "id", true), link("x", "y", "id", false, "other")], names);
    expect(fks).toEqual([
      { col: 1, schema: "public", table: "customers", keyColumn: "id", virtual: false },
      { col: 2, schema: "public", table: "users", keyColumn: "id", virtual: true },
    ]);
  });
  it("skips composite keys and columns not in the result; MySQL only names another database, SQLite has no schema", () => {
    const composite: TableLink = { ...link("customer_id", "customers", "id"), fromColumns: ["customer_id", "note"], toColumns: ["id", "n"] };
    expect(fkColumns(tab, "postgres", [composite, link("gone", "customers", "id")], names)).toEqual([]);
    const my = fkColumns({ table: { ...tab.table, schema: null } } as never, "mysql", [{ ...link("customer_id", "customers", "id"), from: { schema: null, name: "orders" }, to: { schema: null, name: "customers" } }], names);
    expect(my[0]?.schema).toBeNull();
    const other = fkColumns({ table: { ...tab.table, schema: null } } as never, "mysql", [{ ...link("customer_id", "customers", "id"), from: { schema: null, name: "orders" }, to: { schema: "crm", name: "customers" } }], names);
    expect(other[0]?.schema).toBe("crm"); // another database: sent as is, the backend answers 'unavailable' without a query
  });
  it("one entry per column even when two links start there", () => {
    expect(fkColumns(tab, "postgres", [link("customer_id", "customers", "id"), link("customer_id", "people", "id", true)], names)).toHaveLength(1);
  });
});

describe("wantedValues", () => {
  const fks = fkColumns(tab, "postgres", [link("customer_id", "customers", "id"), link("owner_id", "customers", "id", true)], ["id", "customer_id", "owner_id"]);
  const rows = [
    ["1", "7", "7"],
    ["2", "8", null],
    ["3", "7", "9"],
    ["4", "10", "8"],
  ];
  it("only the visible rows, distinct, one request for two columns pointing at the same table", () => {
    const w = wantedValues(fks, rows, 0, 3, new Map());
    expect(w.size).toBe(1);
    expect([...w.values()][0]?.values).toEqual(["7", "8", "9"]);
  });
  it("not again once looked up (found or not); nothing to do when all are known", () => {
    const k = (v: string) => `public\u0001customers\u0001id\u0000${v}`;
    const w = wantedValues(fks, rows, 0, 4, new Map([[k("7"), "Alice"], [k("8"), null]]));
    expect([...w.values()][0]?.values).toEqual(["10", "9"]); // column by column
    expect(wantedValues(fks, rows, 0, 2, new Map([[k("7"), "A"], [k("8"), "B"]])).size).toBe(0);
  });
  it("at most 200 values per table, NULLs and blobs never", () => {
    const many = Array.from({ length: 500 }, (_, i) => ["x", String(i), i % 2 ? null : { blob: { len: 1, hex: "00" } }]);
    const w = wantedValues(fks, many as never, 0, 500, new Map());
    expect([...w.values()][0]?.values).toHaveLength(200);
  });
});

describe("valueFilter (按这个值筛选)", () => {
  it("uses the stored value, not the shown words: 已付款 → status = '1'", () => {
    expect(valueFilter("status", "1", "postgres")).toBe(`"status" = '1'`);
    expect(valueFilter("status", "1", "mysql")).toBe("`status` = '1'");
    expect(valueFilter("amount", "1230", "sqlite")).toBe(`"amount" = '1230'`);
    expect(valueFilter("customer_id", "42", "postgres")).toBe(`"customer_id" = '42'`);
  });
  it("NULL, quotes, and what it refuses", () => {
    expect(valueFilter("s", null, "postgres")).toBe(`"s" IS NULL`);
    expect(valueFilter("s", "it's", "postgres")).toBe(`"s" = 'it''s'`);
    expect(valueFilter(`we"ird`, "1", "postgres")).toBe(`"we""ird" = '1'`);
    expect(valueFilter("s", "a\\b", "mysql")).toBeNull();
    expect(valueFilter("s", "a\u0000b", "sqlite")).toBeNull();
    expect(valueFilter("s", { blob: { len: 1, hex: "00" } }, "postgres")).toBeNull();
  });
});

const src = (p: string) => fs.readFileSync(path.join(__dirname, "../..", p), "utf8");

describe("EditGrid keeps raw values", () => {
  const grid = src("components/grid/EditGrid.tsx");
  it("the shown text only ever becomes displayData (what is drawn), never data", () => {
    const uses = grid.split("\n").filter((l) => /display\?*\.text/.test(l));
    expect(uses).toHaveLength(3);
    // The tip of a cell whose text was cut to the column: the whole text, shown in the tip only.
    expect(uses[0]).toMatch(/^\s*const full = typeof v === "string" \? display\?\.text\?\.\(col, raw\) : undefined;$/);
    expect(uses[1]).toMatch(/const shown = .*display\?\.text\?\.\(col, text\)/);
    expect(grid).toMatch(/return joinTips\(cut, display\?\.hover\?\.\(col, raw\) \?\? notes\?\.value\(col, raw\)\);/);
    // Only to measure how wide the column must be: the result is a number of pixels.
    expect(uses[2]).toMatch(/^\s*const shown = textWidth\(\(display\.text\?\.\(col, raw\) \?\? raw\)\.slice\(0, 60\), `12px \$\{FONT_FAMILY\}`\) \+ 20;$/);
    // Drawn cut to the column with an ellipsis (1.15.0), still only as displayData.
    expect(grid).toMatch(/displayData: shown !== undefined \? fitText\(shown, widths\[col\] \?\? 150\) : displayText\(text\)/);
    expect(grid).not.toMatch(/data: shown/);
    expect(grid).not.toMatch(/data: full|data: cut/);
  });
  it("copy, 复制为, paste, editing and the cell menu's raw value come from the stored values", () => {
    expect(grid).toMatch(/const copy = useCallback\(\(\) => \{[\s\S]*?copyText\(shownValue\(col, row\)\.value\)/);
    expect(grid).toMatch(/const copyAsData = [\s\S]*?cell\(shownValue\(col, row\)\.value\)/);
    expect(grid).toMatch(/display\.menu\(menuCell\[0\], menuCell\[1\], loaded\[menuCell\[1\]\]\?\.\[menuCell\[0\]\]\)/);
    // shownValue is the edit if any, else the loaded value: no display involved.
    const shown = grid.slice(grid.indexOf("const shownValue = useCallback"), grid.indexOf("const readOnlyReason"));
    expect(shown).not.toMatch(/display/);
  });
});

describe("AI and agent code never see names or display rules", () => {
  const roots = ["components/ai", "components/qa", "lib/ai.ts", "lib/aiPlan.ts", "lib/qa.ts", "lib/qaSummary.ts", "lib/agent.ts", "lib/agentText.ts", "lib/notes.ts"];
  const files: string[] = [];
  const walk = (p: string) => {
    const full = path.join(__dirname, "../..", p);
    if (!fs.existsSync(full)) return;
    if (fs.statSync(full).isDirectory()) for (const f of fs.readdirSync(full)) walk(path.join(p, f));
    else if (/\.tsx?$/.test(p)) files.push(p);
  };
  for (const r of roots) walk(r);
  it.each([["noviceDisplay"], ["lib/novice/display"], ["fkLabels"], ["displaySetTable"], ["displayGet"], ["LabelsOut"]])("no %s", (word) => {
    expect(files.length).toBeGreaterThan(5);
    const hits = files.filter((f) => src(f).includes(word));
    expect(hits).toEqual([]);
  });
});

describe("menu names in the tips", () => {
  it("the no-name tip names the menu exactly as the menu shows it, in both languages", async () => {
    const zhN = (await import("@/i18n/zh/novice")).default as Record<string, string>;
    const enN = (await import("@/i18n/en/novice")).default as Record<string, string>;
    for (const d of [zhN, enN]) {
      expect(d.fkNoLabelTip).toContain(d.labelColumnMenu);
      expect(d.ruleMoneyTip).toContain("{currency}");
      expect(d.ruleMoneyTip).not.toContain("{symbol}");
    }
    expect(enN.ruleMoneyTip).not.toMatch(/\$money/);
  });
});
