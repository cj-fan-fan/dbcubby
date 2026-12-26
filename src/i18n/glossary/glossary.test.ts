import { describe, expect, it } from "vitest";

import en from "./en";
import zh from "./zh";

const CJK = /[　-〿㐀-鿿＀-￯]/;

describe("glossary", () => {
  it("has the same terms in both languages, each complete", () => {
    expect(Object.keys(en).sort()).toEqual(Object.keys(zh).sort());
    for (const g of [zh, en]) {
      for (const [id, e] of Object.entries(g)) {
        expect(e.id).toBe(id);
        expect(e.term.trim()).not.toBe("");
        expect(e.short.trim()).not.toBe("");
        expect(e.example.trim()).not.toBe("");
        for (const s of e.see) expect(g[s], `${id} → ${s}`).toBeDefined();
        expect(e.see).not.toContain(id);
      }
    }
  });

  it("lists the same tools, in the same order, in both languages", () => {
    for (const id of Object.keys(zh) as (keyof typeof zh)[]) {
      expect(en[id].see).toEqual(zh[id].see);
      expect(en[id].project.length).toBe(zh[id].project.length);
    }
  });

  it("has no Chinese in the English glossary", () => {
    for (const e of Object.values(en)) {
      const all = [e.term, e.short, e.example, ...e.project.flatMap((p) => [p.tool, p.text])];
      for (const s of all) expect(s, s).not.toMatch(CJK);
    }
  });

  it("covers the words the task names", () => {
    for (const id of ["primaryKey", "foreignKey", "index", "null", "transaction", "migration", "schema", "connectionPool", "production", "backup", "readOnly"])
      expect(zh).toHaveProperty(id);
  });
});
