import { describe, expect, it } from "vitest";
import { notSingle, writes } from "./aiPlan";

// 1.9.0: the estimate after accepting and 为什么慢 explained the whole text, so the
// DELETE in `SELECT 1; DELETE …` ran.
describe("plans of AI statements", () => {
  it("refuses more than one statement", () => {
    for (const d of ["postgres", "mysql", "sqlite"] as const) {
      expect(notSingle("SELECT 1; DELETE FROM t", d)).toContain("2 条语句");
      expect(notSingle("SELECT 1;\nDELETE FROM t;", d)).toContain("2 条语句");
      expect(notSingle("SELECT * FROM t WHERE id = 1; DELETE FROM t WHERE id = 2", d)).toContain("2 条语句");
      expect(notSingle("SELECT 1;", d)).toBeNull();
      expect(notSingle("SELECT 1; -- note", d)).toBeNull();
      expect(notSingle("SELECT ';' AS x", d)).toBeNull();
      expect(notSingle("  ", d)).toBe("没有语句");
    }
  });
  it("tells writes apart", () => {
    expect(writes("DELETE FROM t WHERE id = 1", "postgres")).toBe(true);
    expect(writes("WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x", "postgres")).toBe(true);
    expect(writes("UPDATE t SET a = 1", "mysql")).toBe(true);
    expect(writes("SELECT * FROM t FOR UPDATE", "postgres")).toBe(false);
    expect(writes("SELECT 'DELETE' AS x FROM t", "postgres")).toBe(false);
    expect(writes("SELECT * FROM t", "sqlite")).toBe(false);
  });
});

describe("plain http addresses", async () => {
  const { plainHttpElsewhere } = await import("./ai");
  it("warns for http to anywhere but this computer", () => {
    for (const u of ["http://10.1.2.3:11434/v1", "http://127.1:8080/v1", "http://ollama.local/v1", "HTTP://example.com/v1"]) expect(plainHttpElsewhere(u)).toBe(true);
    for (const u of ["http://localhost:11434/v1", "http://127.0.0.1:1234/v1", "http://[::1]:1/v1", "https://example.com/v1", ""]) expect(plainHttpElsewhere(u)).toBe(false);
  });
});
