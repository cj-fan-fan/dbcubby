// 术语表 (1.15.0): English words find entries in the Chinese list, and ↑ / ↓ move
// through the list from the search box.
import { describe, expect, it, vi } from "vitest";

vi.mock("@/lib/api", () => ({ api: new Proxy({}, { get: () => () => Promise.resolve(null) }) }));

import en from "@/i18n/glossary/en";
import zh from "@/i18n/glossary/zh";
import type { GlossaryEntry, TermId } from "@/i18n/glossary";

import { matches, step } from "./GlossaryDialog";

const found = (q: string) => Object.values(zh).filter((e) => matches(e, q, en[e.id])).map((e) => e.id);

describe("English search in the Chinese glossary", () => {
  it.each([
    ["lock", "lock"],
    ["deadlock", "lock"],
    ["foreign key", "foreignKey"],
    ["primary key", "primaryKey"],
    ["Transaction", "transaction"],
    ["migration", "migration"],
  ] as [string, TermId][])("%s → %s", (q, id) => {
    expect(found(q)).toContain(id);
  });
  it("Chinese still works, and nothing matches nonsense", () => {
    expect(found("外键")).toContain("foreignKey");
    expect(found("n115 zzz")).toEqual([]);
  });
  it("without the English entry, only the Chinese text is searched", () => {
    expect(matches(zh.lock, "deadlock")).toBe(false);
  });
});

describe("↑ / ↓", () => {
  const list = [zh.table, zh.rowColumn, zh.primaryKey] as GlossaryEntry[];
  it("moves one entry and stays at the ends", () => {
    expect(step(list, "table", 1)).toBe("rowColumn");
    expect(step(list, "primaryKey", 1)).toBe("primaryKey");
    expect(step(list, "table", -1)).toBe("table");
    expect(step(list, "rowColumn", -1)).toBe("table");
  });
  it("from nothing selected: the first (↓) or the last (↑); an empty list: nothing", () => {
    expect(step(list, undefined, 1)).toBe("table");
    expect(step(list, undefined, -1)).toBe("primaryKey");
    expect(step([], "table", 1)).toBeUndefined();
  });
  it("the search box handles the keys", async () => {
    const fs = await import("node:fs");
    const path = await import("node:path");
    const src = fs.readFileSync(path.join(__dirname, "GlossaryDialog.tsx"), "utf8");
    expect(src).toMatch(/onKeyDown=\{onKey\}/);
    expect(src).toMatch(/e\.key === "ArrowDown" \|\| e\.key === "ArrowUp"/);
    expect(src).toMatch(/e\.key === "Enter" && shown/);
  });
});
