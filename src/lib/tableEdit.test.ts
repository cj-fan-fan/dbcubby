import { describe, expect, it } from "vitest";

import {
  addRows,
  applySaved,
  buildChanges,
  checkValue,
  deleteRows,
  describeRow,
  editCount,
  formatJson,
  keyId,
  looksTemporal,
  NO_EDITS,
  nowText,
  parseTsv,
  pastedValue,
  removeNewRows,
  revertRows,
  rowKeys,
  setExisting,
  setNew,
  toTsv,
  undeleteRows,
} from "./tableEdit";
import type { EditColumn, QueryResult, TableMeta } from "./types";

const col = (name: string, editor: EditColumn["editor"], extra: Partial<EditColumn> = {}): EditColumn => ({
  name,
  typeName: editor,
  editor,
  nullable: true,
  default: null,
  auto: false,
  key: false,
  readOnly: null,
  values: null,
  ...extra,
});

const meta: TableMeta = {
  kind: "table",
  columns: [col("a", "integer", { key: true, nullable: false }), col("b", "integer", { key: true, nullable: false }), col("note", "text")],
  key: { kind: "primary", name: null, columns: ["a", "b"] },
  readOnly: null,
};

const result: QueryResult = {
  columns: [
    { name: "note", typeName: "text", kind: "text" },
    { name: "b", typeName: "int", kind: "number" },
    { name: "a", typeName: "int", kind: "number" },
  ],
  rows: [
    ["x", "1", "10"],
    [null, "2", "10"],
  ],
  hasMore: false,
  rowsAffected: null,
  isQuery: true,
  elapsedMs: 1,
};

const text = (value: string) => ({ kind: "text" as const, value });

describe("row keys", () => {
  it("composite keys in key order, whatever the column order", () => {
    const keys = rowKeys(meta, result);
    expect(keys[0]).toEqual([
      { column: "a", value: "10" },
      { column: "b", value: "1" },
    ]);
    expect(keyId(keys[0]!)).toBe('["10","1"]');
  });

  it("no key, read-only table or NULL in the key: rows cannot be found again", () => {
    expect(rowKeys({ ...meta, key: null }, result)).toEqual([null, null]);
    expect(rowKeys({ ...meta, readOnly: { code: "view", message: "", hint: null } }, result)).toEqual([null, null]);
    const withNull = { ...result, rows: [["x", null, "1"]] };
    expect(rowKeys(meta, withNull)).toEqual([null]);
  });

  it("SQLite rowid tables use the rowids of the page", () => {
    const m: TableMeta = { ...meta, key: { kind: "rowid", name: null, columns: ["_rowid_"] } };
    expect(rowKeys(m, { ...result, rowIds: ["7", "9"] })[1]).toEqual([{ column: "_rowid_", value: "9" }]);
  });
});

describe("edits", () => {
  const [k1, k2] = rowKeys(meta, result) as NonNullable<ReturnType<typeof rowKeys>[number]>[];

  it("setting a cell back to what was loaded drops the edit", () => {
    let e = setExisting(NO_EDITS, k1, "note", "x", text("y"));
    expect(editCount(e)).toBe(1);
    e = setExisting(e, k1, "note", "x", text("z"));
    expect(e.updates[keyId(k1)].old).toEqual({ note: "x" });
    e = setExisting(e, k1, "note", "x", text("x"));
    expect(e).toEqual(NO_EDITS);
  });

  it("NULL and empty string are different values", () => {
    let e = setExisting(NO_EDITS, k2, "note", null, text(""));
    expect(editCount(e)).toBe(1);
    e = setExisting(e, k2, "note", null, { kind: "null" });
    expect(editCount(e)).toBe(0);
    expect(editCount(setExisting(NO_EDITS, k1, "note", "x", { kind: "default" }))).toBe(1);
  });

  it("deleting a row drops its cell edits; counts rows", () => {
    let e = setExisting(NO_EDITS, k1, "note", "x", text("y"));
    e = deleteRows(e, [k1, k2]);
    expect(editCount(e)).toBe(2);
    expect(e.updates).toEqual({});
    // A deleted row cannot be edited.
    expect(setExisting(e, k1, "note", "x", text("q"))).toBe(e);
    e = undeleteRows(e, [k2]);
    expect(Object.keys(e.deletes)).toEqual([keyId(k1)]);
  });

  it("reverting a row drops its edits and its deletion, nothing else", () => {
    let e = setExisting(NO_EDITS, k1, "note", "x", text("y"));
    e = deleteRows(e, [k2]);
    e = addRows(e, [{}]).edits;
    const back = revertRows(e, [k1, k2]);
    expect(back.updates).toEqual({});
    expect(back.deletes).toEqual({});
    expect(back.inserts).toHaveLength(1);
    expect(revertRows(NO_EDITS, [k1])).toBe(NO_EDITS);
  });

  it("new rows: DEFAULT leaves the column out", () => {
    const { edits, ids } = addRows(NO_EDITS, [{}, { note: text("n") }]);
    let e = setNew(edits, ids[0], "note", text("hello"));
    e = setNew(e, ids[1], "note", { kind: "default" });
    expect(e.inserts.map((r) => r.values)).toEqual([{ note: text("hello") }, {}]);
    expect(editCount(e)).toBe(2);
    expect(removeNewRows(e, [ids[0]]).inserts.map((r) => r.id)).toEqual([ids[1]]);
  });

  it("builds deletes, updates and inserts with their origin", () => {
    let e = setExisting(NO_EDITS, k1, "note", "x", { kind: "null" });
    e = deleteRows(e, [k2]);
    const added = addRows(e, [{ a: text("3"), b: text("4") }]);
    const { changes, refs } = buildChanges(added.edits);
    expect(changes).toEqual([
      { op: "delete", key: k2 },
      { op: "update", key: k1, old: [{ column: "note", value: "x" }], set: [{ column: "note", value: { kind: "null" } }] },
      {
        op: "insert",
        set: [
          { column: "a", value: text("3") },
          { column: "b", value: text("4") },
        ],
      },
    ]);
    expect(refs).toEqual([
      { op: "delete", id: keyId(k2) },
      { op: "update", id: keyId(k1) },
      { op: "insert", id: added.ids[0] },
    ]);
  });

  it("names the row a failed change came from", () => {
    let e = setExisting(NO_EDITS, k1, "note", "x", text("y"));
    e = deleteRows(e, [k2]);
    const added = addRows(e, [{}, {}]);
    const { refs } = buildChanges(added.edits);
    expect(refs.map((r) => describeRow(added.edits, r))).toEqual([
      `要删除的行（${k2.map((k) => `${k.column} = ${k.value}`).join(", ")}）`,
      `修改的行（${k1.map((k) => `${k.column} = ${k.value}`).join(", ")}）`,
      "新增的第 1 行",
      "新增的第 2 行",
    ]);
    expect(describeRow(NO_EDITS, { op: "update", id: "gone" })).toBe("修改的行");
  });

  it("applies saved rows to the page", () => {
    const keys = rowKeys(meta, result);
    let e = setExisting(NO_EDITS, k1, "note", "x", text("y"));
    e = deleteRows(e, [k2]);
    e = addRows(e, [{ a: text("3"), b: text("4") }]).edits;
    const { refs } = buildChanges(e);
    // Saved rows are in table order (a, b, note).
    const out = applySaved(result, meta, keys, refs, {
      tx: { status: "idle", statements: 0, startedAt: null, lost: false },
      committed: true,
      statements: 3,
      elapsedMs: 1,
      rows: [
        { change: 1, row: ["10", "1", "y"], rowId: null },
        { change: 2, row: ["3", "4", "default note"], rowId: null },
      ],
    });
    expect(out.complete).toBe(true);
    expect(out.result.rows).toEqual([
      ["y", "1", "10"],
      ["default note", "4", "3"],
    ]);
  });
});

describe("values", () => {
  it("checks numbers, booleans, JSON, enums and sets", () => {
    expect(checkValue(col("n", "integer"), "-12", "mysql")).toBeNull();
    expect(checkValue(col("n", "integer"), "1.5", "mysql")).toBe("请输入整数");
    expect(checkValue(col("n", "decimal"), "123456789012345678901234567890.123456789", "postgres")).toBeNull();
    expect(checkValue(col("n", "decimal"), "NaN", "postgres")).toBeNull();
    expect(checkValue(col("n", "decimal"), "NaN", "mysql")).not.toBeNull();
    expect(checkValue(col("f", "bool"), "true", "postgres")).toBeNull();
    expect(checkValue(col("f", "bool"), "true", "mysql")).not.toBeNull();
    expect(checkValue(col("j", "json"), '{"a": 1}', "mysql")).toBeNull();
    expect(checkValue(col("j", "json"), "{a: 1}", "mysql")).toMatch(/^JSON 格式不对/);
    expect(checkValue(col("e", "enum", { values: ["s", "m"] }), "l", "mysql")).toBe("只能是：s、m");
    expect(checkValue(col("s", "set", { values: ["a", "b"] }), "a,b", "mysql")).toBeNull();
    expect(checkValue(col("s", "set", { values: ["a", "b"] }), "", "mysql")).toBeNull();
    expect(checkValue(col("s", "set", { values: ["a", "b"] }), "a,c", "mysql")).toBe("不是可选值：c");
    expect(checkValue(col("b", "bit"), "b'101'", "mysql")).toBeNull();
  });

  it("pasted empty cells are NULL except in text columns", () => {
    expect(pastedValue(col("t", "text"), "", "mysql")).toEqual(text(""));
    expect(pastedValue(col("n", "integer"), "", "mysql")).toEqual({ kind: "null" });
    expect(pastedValue(col("n", "integer", { nullable: false }), "", "mysql")).toBeNull();
    expect(pastedValue(col("n", "integer"), "abc", "mysql")).toBe("invalid");
  });

  it("dates and times", () => {
    expect(looksTemporal(col("d", "date"), "2024-02-29")).toBe(true);
    expect(looksTemporal(col("d", "dateTimeTz"), "2024-02-29 10:00:00+08")).toBe(true);
    expect(looksTemporal(col("d", "dateTime"), "2024-02-29T10:00:00.123")).toBe(true);
    expect(looksTemporal(col("d", "date"), "29/02/2024")).toBe(false);
    const at = new Date(2024, 0, 2, 3, 4, 5);
    expect(nowText(col("d", "dateTime"), at)).toBe("2024-01-02 03:04:05");
    expect(nowText(col("d", "date"), at)).toBe("2024-01-02");
    expect(nowText(col("d", "dateTimeTz"), at)).toMatch(/^2024-01-02 03:04:05[+-]\d{2}:\d{2}$/);
  });
});

describe("clipboard", () => {
  it("parses Excel / Numbers text", () => {
    expect(parseTsv("a\tb\nc\td\n")).toEqual([
      ["a", "b"],
      ["c", "d"],
    ]);
    expect(parseTsv("a\tb\r\nc\td\r\n")).toEqual([
      ["a", "b"],
      ["c", "d"],
    ]);
    expect(parseTsv('"two\nlines"\t"say ""hi"""\nx\t')).toEqual([
      ["two\nlines", 'say "hi"'],
      ["x", ""],
    ]);
    expect(parseTsv("single")).toEqual([["single"]]);
    expect(parseTsv('5" screen\tok')).toEqual([['5" screen', "ok"]]);
    expect(parseTsv("中文 😀\t\t")).toEqual([["中文 😀", "", ""]]);
  });

  it("writes what it parses", () => {
    const rows = [
      ["a\tb", 'q"uote', "line\nbreak"],
      ["", "😀", "plain"],
    ];
    expect(parseTsv(toTsv(rows))).toEqual(rows);
    expect(toTsv([["1", "2"]])).toBe("1\t2");
  });
});

describe("JSON formatting", () => {
  it("keeps numbers as written", () => {
    expect(formatJson('{"big":12345678901234567890,"d":0.10000000000000000001,"a":[1,{}],"s":"x: {y}"}')).toBe(
      '{\n  "big": 12345678901234567890,\n  "d": 0.10000000000000000001,\n  "a": [\n    1,\n    {}\n  ],\n  "s": "x: {y}"\n}',
    );
    expect(formatJson('"esc \\" quote"')).toBe('"esc \\" quote"');
    expect(formatJson("[ ]")).toBe("[]");
  });

  it("puts it back on one line", () => {
    expect(formatJson('{\n  "a": [1, 2.50],\n  "s": "x: , y"\n}', null)).toBe('{"a":[1,2.50],"s":"x: , y"}');
  });

  it("rejects invalid JSON", () => {
    expect(() => formatJson("{a:1}")).toThrow();
  });
});
