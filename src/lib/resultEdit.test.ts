import { describe, expect, it } from "vitest";

import { applySavedGroups, buildGroups, editsCount, noEdits, resultModel } from "./resultEdit";
import { addRows, deleteRows, setExisting, setNew } from "./tableEdit";
import type { EditColumn, QueryResult, ResultEditInfo, TableMeta, TableRef } from "./types";

const col = (name: string, extra: Partial<EditColumn> = {}): EditColumn => ({
  name,
  typeName: "text",
  editor: "text",
  nullable: true,
  default: null,
  auto: false,
  key: false,
  readOnly: null,
  values: null,
  ...extra,
});

const table = (name: string): TableRef => ({ database: "db", name });

const meta = (columns: EditColumn[], key: string[]): TableMeta => ({
  kind: "table",
  columns,
  key: { kind: "primary", name: null, columns: key },
  readOnly: null,
});

const P = meta([col("id", { key: true, editor: "integer" }), col("name"), col("note")], ["id"]);
const C = meta([col("id", { key: true, editor: "integer" }), col("p_id", { editor: "integer" }), col("label")], ["id"]);

const result = (names: string[], rows: (string | null)[][]): QueryResult => ({
  columns: names.map((name) => ({ name, typeName: "text", kind: "text" })),
  rows,
  hasMore: false,
  rowsAffected: null,
  isQuery: true,
  elapsedMs: 1,
});

/** `SELECT id, name AS n, upper(name) AS e FROM p` */
const single: ResultEditInfo = {
  sources: [{ table: table("p"), meta: P, key: [0], readOnly: null, certain: true }],
  columns: [
    { source: 0, column: "id", readOnly: null },
    { source: 0, column: "name", readOnly: null },
    { source: null, column: null, readOnly: "表达式、函数或常量的结果，不是表里的列，只读" },
  ],
  rows: true,
  readOnly: null,
};

/** `SELECT p.id, p.name, c.id AS cid, c.label FROM p JOIN c` */
const join: ResultEditInfo = {
  sources: [
    { table: table("p"), meta: P, key: [0], readOnly: null, certain: true },
    { table: table("c"), meta: C, key: [2], readOnly: null, certain: true },
  ],
  columns: [
    { source: 0, column: "id", readOnly: null },
    { source: 0, column: "name", readOnly: null },
    { source: 1, column: "id", readOnly: null },
    { source: 1, column: "label", readOnly: null },
  ],
  rows: false,
  readOnly: null,
};

describe("resultModel", () => {
  it("maps an aliased column to its table column and keeps expressions read-only", () => {
    const r = result(["id", "n", "e"], [["1", "a", "A"], ["2", "b", "B"]]);
    const m = resultModel(single, r);
    expect(m.colNames).toEqual(["id", "name", "e"]);
    expect(m.colReadOnly[0]).toBeNull();
    expect(m.colReadOnly[1]).toBeNull();
    expect(m.colReadOnly[2]).toContain("表达式");
    expect(m.rowSource).toBe(0);
    expect(m.readOnly).toBeNull();
    expect(m.sources[0].keys[1]).toEqual([{ column: "id", value: "2" }]);
  });

  it("makes a table read-only when its key repeats among the loaded rows", () => {
    // p 1 joined to two children: one p row shows twice.
    const r = result(["id", "name", "cid", "label"], [["1", "a", "10", "x"], ["1", "a", "11", "y"], ["2", "b", "20", "z"]]);
    const m = resultModel(join, r);
    expect(m.sources[0].readOnly).toContain("不止一次");
    expect(m.sources[1].readOnly).toBeNull();
    expect(m.colReadOnly).toEqual([m.sources[0].readOnly, m.sources[0].readOnly, null, null]);
    expect(m.rowSource).toBeNull();
    expect(m.readOnly).toBeNull();
  });

  it("says why when nothing can be edited", () => {
    const info: ResultEditInfo = {
      sources: [{ table: table("p"), meta: P, key: [], readOnly: { short: "缺少主键 id", message: "缺少主键 id", hint: "把 id 加进 SELECT 就能编辑。" }, certain: true }],
      columns: [{ source: 0, column: "name", readOnly: null }],
      rows: false,
      readOnly: "缺少主键 id",
    };
    const m = resultModel(info, result(["name"], [["a"]]));
    expect(m.readOnly).toBe("缺少主键 id");
    expect(m.colReadOnly[0]).toContain("把 id 加进 SELECT");
  });

  it("rows with a NULL key cannot be found again", () => {
    const m = resultModel(single, result(["id", "n", "e"], [[null, "a", "A"]]));
    expect(m.sources[0].keys[0]).toBeNull();
  });
});

describe("buildGroups", () => {
  it("checks every loaded column of the table and uses table column names", () => {
    const r = result(["id", "n", "e"], [["1", "a", "A"]]);
    const m = resultModel(single, r);
    let e = noEdits(1);
    e = [setExisting(e[0], m.sources[0].keys[0]!, "name", "a", { kind: "text", value: "b" })];
    const { groups, refs } = buildGroups(m, e, r);
    expect(groups).toEqual([
      {
        table: table("p"),
        key: ["id"],
        changes: [
          {
            op: "update",
            key: [{ column: "id", value: "1" }],
            old: [{ column: "name", value: "a" }],
            set: [{ column: "name", value: { kind: "text", value: "b" } }],
          },
        ],
      },
    ]);
    expect(refs).toEqual([{ source: 0, refs: [{ op: "update", id: '["1"]' }] }]);
  });

  it("adds the row's other columns of the same table to old (JOIN, two groups)", () => {
    const r = result(["id", "name", "cid", "label"], [["1", "a", "10", "x"]]);
    const m = resultModel(join, r);
    const e = [
      setExisting(noEdits(1)[0], m.sources[0].keys[0]!, "name", "a", { kind: "text", value: "b" }),
      setExisting(noEdits(1)[0], m.sources[1].keys[0]!, "label", "x", { kind: "null" }),
    ];
    const { groups } = buildGroups(m, e, r);
    expect(groups.map((g) => g.table.name)).toEqual(["p", "c"]);
    expect(groups[1].changes[0]).toMatchObject({ op: "update", key: [{ column: "id", value: "10" }], old: [{ column: "label", value: "x" }] });
    expect(editsCount(e)).toBe(2);
  });

  it("puts loaded values of unedited columns into old", () => {
    const info: ResultEditInfo = {
      ...single,
      columns: [...single.columns.slice(0, 2), { source: 0, column: "note", readOnly: null }],
    };
    const r = result(["id", "n", "note"], [["1", "a", null]]);
    const m = resultModel(info, r);
    const e = [setExisting(noEdits(1)[0], m.sources[0].keys[0]!, "name", "a", { kind: "text", value: "b" })];
    const change = buildGroups(m, e, r).groups[0].changes[0];
    expect(change.op === "update" && change.old).toEqual([
      { column: "name", value: "a" },
      { column: "note", value: null },
    ]);
  });
});

describe("applySavedGroups", () => {
  it("updates only the saved table's cells, drops deleted rows, appends new rows", () => {
    const r = result(["id", "n", "e"], [["1", "a", "A"], ["2", "b", "B"]]);
    const m = resultModel(single, r);
    let e = noEdits(1)[0];
    e = setExisting(e, m.sources[0].keys[0]!, "name", "a", { kind: "text", value: "z" });
    e = deleteRows(e, [m.sources[0].keys[1]!]);
    const added = addRows(e, [{}]);
    e = setNew(added.edits, added.ids[0], "name", { kind: "text", value: "new" });
    const { groups, refs } = buildGroups(m, [e], r);
    const changes = groups[0].changes.map((c) => c.op);
    expect(changes).toEqual(["delete", "update", "insert"]);
    const out = applySavedGroups(r, m, refs, {
      tx: { status: "idle", statements: 0, startedAt: null, lost: false },
      committed: true,
      statements: 3,
      elapsedMs: 1,
      rows: [
        [
          { change: 1, row: ["1", "Z", "n1"], rowId: null },
          { change: 2, row: ["3", "new", null], rowId: null },
        ],
      ],
    });
    expect(out.complete).toBe(true);
    // The expression column keeps what was loaded (it may be stale: the status bar says so).
    expect(out.result.rows).toEqual([
      ["1", "Z", "A"],
      ["3", "new", null],
    ]);
  });

  it("reports rows that were not read back", () => {
    const r = result(["id", "n", "e"], [["1", "a", "A"]]);
    const m = resultModel(single, r);
    const e = setExisting(noEdits(1)[0], m.sources[0].keys[0]!, "name", "a", { kind: "text", value: "z" });
    const { refs } = buildGroups(m, [e], r);
    const out = applySavedGroups(r, m, refs, {
      tx: { status: "idle", statements: 0, startedAt: null, lost: false },
      committed: true,
      statements: 1,
      elapsedMs: 1,
      rows: [[]],
    });
    expect(out.complete).toBe(false);
    expect(out.result.rows).toEqual(r.rows);
  });
});
