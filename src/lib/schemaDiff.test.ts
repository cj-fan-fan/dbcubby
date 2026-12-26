import { describe, expect, it } from "vitest";

import { counts, defaultSelection, groupObjects, lineDiff, type ObjectDiff, patterns, prefsKey, sameSide } from "./schemaDiff";

function obj(key: string, status: ObjectDiff["status"], syncable = true): ObjectDiff {
  const [kind, name] = key.split(":") as [ObjectDiff["kind"], string];
  return {
    key,
    kind,
    name,
    status,
    changes: [],
    notes: [],
    nameOnly: [],
    droppedColumns: [],
    addedColumns: [],
    renameHints: [],
    sourceDdl: null,
    targetDdl: null,
    syncable,
  };
}

describe("schema diff helpers", () => {
  const objects = [
    obj("table:orders", "different"),
    obj("table:new_t", "onlySource"),
    obj("table:old_t", "onlyTarget"),
    obj("view:v", "same"),
    obj("function:f()", "different", false),
  ];

  it("checks what would be created or changed, not what only the target has", () => {
    expect(defaultSelection(objects)).toEqual(["table:orders", "table:new_t"]);
  });

  it("groups by status with search", () => {
    const g = groupObjects(objects, "_T");
    expect(g.onlySource.map((o) => o.name)).toEqual(["new_t"]);
    expect(g.onlyTarget.map((o) => o.name)).toEqual(["old_t"]);
    expect(g.different).toEqual([]);
    expect(groupObjects(objects, "").different.map((o) => o.name)).toEqual(["orders", "f()"]);
    expect(groupObjects(objects, "视图").same.map((o) => o.name)).toEqual(["v"]);
    expect(counts(objects)).toEqual({ onlySource: 1, onlyTarget: 1, different: 2, same: 1 });
  });

  it("aligns DDL lines side by side", () => {
    const a = "CREATE TABLE t (\n  id int,\n  amount decimal(12,2),\n  note text\n)";
    const b = "CREATE TABLE t (\n  id int,\n  amount decimal(10,2),\n  legacy int,\n  note text\n)";
    const rows = lineDiff(a, b);
    expect(rows.map((r) => r.kind)).toEqual(["same", "same", "changed", "added", "same", "same"]);
    expect(rows[2]).toEqual({ left: "  amount decimal(12,2),", right: "  amount decimal(10,2),", kind: "changed" });
    expect(rows[3]).toEqual({ left: null, right: "  legacy int,", kind: "added" });
    expect(lineDiff("x", "")).toEqual([{ left: "x", right: null, kind: "removed" }]);
    expect(lineDiff("", "")).toEqual([]);
  });

  it("keys, sides and patterns", () => {
    const s = { connId: "a", database: "db", schema: "public" };
    const t = { connId: "a", database: "db", schema: "other" };
    expect(prefsKey(s, t)).toBe("a|db|public→a|db|other");
    expect(sameSide(s, { ...s })).toBe(true);
    expect(sameSide(s, t)).toBe(false);
    expect(patterns(" tmp_*, *_bak，x  y ")).toEqual(["tmp_*", "*_bak", "x", "y"]);
  });
});
