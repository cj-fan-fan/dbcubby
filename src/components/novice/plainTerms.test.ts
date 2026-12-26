// 大白话 (1.15.0): related words and wording that fit the error.
import { describe, expect, it, vi } from "vitest";

vi.mock("@/lib/api", () => ({ api: new Proxy({}, { get: () => () => Promise.resolve(null) }) }));

import en from "@/i18n/en/plain";
import zh from "@/i18n/zh/plain";
import { classify } from "@/lib/plain/classify";

import { PLAIN_TERMS } from "./PlainError";

describe("related words", () => {
  it("a missing privilege (PG 42501, MySQL 1142) doesn't point to RLS", () => {
    expect(classify({ kind: "query", message: "permission denied for table t", code: "42501" }, "postgres")).toBe("permission");
    expect(classify({ kind: "query", message: "SELECT command denied", code: "1142 (42000)" }, "mysql")).toBe("permission");
    expect(PLAIN_TERMS.permission).toEqual(["permission"]);
  });
  it("no such column doesn't point to migrations", () => {
    expect(PLAIN_TERMS.noColumn).not.toContain("migration");
    expect(PLAIN_TERMS.noColumn).toContain("rowColumn");
  });
});

describe("MongoDB wording", () => {
  it("E11000 speaks of fields and documents, not columns and rows", () => {
    expect(classify({ kind: "query", message: "E11000 duplicate key error", code: "11000" }, "mongodb")).toBe("uniqueDoc");
    for (const t of [zh.uniqueDoc, zh.uniqueDocDo]) {
      expect(t).toMatch(/字段|文档/);
      expect(t).not.toMatch(/列|行/);
    }
    expect(`${en.uniqueDoc} ${en.uniqueDocDo}`).toMatch(/field|document/);
    expect(`${en.uniqueDoc} ${en.uniqueDocDo}`).not.toMatch(/\b(column|row)s?\b/);
    expect(PLAIN_TERMS.uniqueDoc).toContain("collection");
  });
  it("BadValue (unknown operator) isn't 'the value's format'", () => {
    expect(classify({ kind: "query", message: "unknown top level operator: $nope", code: "2 BadValue" }, "mongodb")).toBe("mongoBadValue");
    expect(zh.mongoBadValue).not.toContain("值的格式不对");
    expect(zh.mongoBadValue).toContain("操作符");
    expect(en.mongoBadValue).not.toMatch(/right format/);
  });
});
