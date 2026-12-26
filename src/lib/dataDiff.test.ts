import { describe, expect, it } from "vitest";

import {
  buildOptions,
  columnChoices,
  pairableTargets,
  pairColumn,
  pairingOptions,
  restorePairings,
  setPairing,
  type Counts,
  DIFFERENT,
  gridLines,
  ONLY_SOURCE,
  ONLY_TARGET,
  pickedText,
  restoreChoices,
  type RowOut,
  type SavedPrefs,
  sortTables,
  type TableInfo,
  type TableResult,
  toPrefs,
  totals,
} from "./dataDiff";

function info(name: string, reason: string | null = null, columns = ["id", "a", "b"]): TableInfo {
  return {
    name,
    target: null,
    reason,
    key: ["id"],
    matchBy: reason ? null : "key",
    matchText: reason ? "" : "主键",
    primaryKey: !reason,
    keyChoices: ["id", ...columns],
    sourceColumns: ["id", ...columns],
    targetColumns: ["id", ...columns],
    columnPairs: [],
    columns,
    notCompared: [],
    notes: [],
    estRows: 0,
    onlyIn: null,
  };
}

const side = (database: string) => ({ connId: "c", database, schema: null });

describe("data diff choices", () => {
  const tables = [info("users"), info("orders"), info("logs", "两边都没有主键，也没有非空的唯一键")];

  it("checks every comparable table by default", () => {
    const c = restoreChoices(tables, null);
    expect(Object.keys(c)).toEqual(["users", "orders"]);
    expect(c.users).toEqual({ checked: true, ignore: [], filter: "" });
  });

  it("restores what was remembered, new tables checked, gone columns dropped", () => {
    const saved: SavedPrefs = {
      source: side("a"),
      target: side("b"),
      unchecked: ["orders"],
      tables: [{ name: "users", ignore: ["a", "gone"], filter: "id > 5" }],
      trimTrailing: true,
    };
    const c = restoreChoices([...tables, info("new_t")], saved);
    expect(c.orders.checked).toBe(false);
    expect(c.new_t.checked).toBe(true);
    expect(c.users).toEqual({ checked: true, ignore: ["a"], filter: "id > 5" });
  });

  it("a table picked from the sidebar is the only one checked", () => {
    const c = restoreChoices(tables, null, ["orders"]);
    expect(c.users.checked).toBe(false);
    expect(c.orders.checked).toBe(true);
  });

  it("builds the options of the checked tables", () => {
    const c = restoreChoices(tables, null);
    c.orders = { checked: false, ignore: [], filter: "" };
    c.users = { checked: true, ignore: ["b"], filter: "  " };
    expect(buildOptions(c, false)).toEqual({ tables: [{ name: "users", ignore: ["b"], filter: null }], trimTrailing: false });
  });

  it("remembers changes and keeps settings of tables not listed now", () => {
    const old: SavedPrefs = { source: side("a"), target: side("b"), unchecked: ["archive"], tables: [{ name: "archive", ignore: ["x"], filter: null }], trimTrailing: false };
    const c = restoreChoices(tables, null);
    c.orders.checked = false;
    c.users.filter = "id < 10";
    const p = toPrefs(side("a"), side("b"), c, true, old);
    expect(p.unchecked.sort()).toEqual(["archive", "orders"]);
    expect(p.tables).toEqual([
      { name: "archive", ignore: ["x"], filter: null },
      { name: "users", ignore: [], filter: "id < 10" },
    ]);
    expect(p.trimTrailing).toBe(true);
  });
});

describe("data diff grid and totals", () => {
  const row = (seq: number, kind: RowOut["kind"]): RowOut => ({
    seq,
    kind,
    picked: kind !== ONLY_TARGET,
    src: kind === ONLY_TARGET ? null : ["1"],
    tgt: kind === ONLY_SOURCE ? null : ["1"],
    cols: kind === DIFFERENT ? [0] : [],
  });

  it("shows a differing row as two lines, source first", () => {
    const lines = gridLines([row(1, ONLY_SOURCE), row(2, DIFFERENT), row(3, ONLY_TARGET)]);
    expect(lines.map((l) => [l.row.seq, l.side, l.first])).toEqual([
      [1, "src", true],
      [2, "src", true],
      [2, "tgt", false],
      [3, "tgt", true],
    ]);
  });

  it("adds up the picks", () => {
    const p = totals([
      { name: "a", on: true, kinds: [true, false, true], picked: { insert: 2, update: 1, delete: 0 } },
      { name: "b", on: true, kinds: [true, true, true], picked: { insert: 1000, update: 0, delete: 3 } },
    ]);
    expect(p).toEqual({ insert: 1002, update: 1, delete: 3 });
    expect(pickedText(p)).toBe("插入 1,002、更新 1、删除 3");
  });

  it("puts tables with differences first", () => {
    const counts = (n: number): Counts => ({ onlySource: n, onlyTarget: 0, different: 0, same: 10, sourceRows: 10 + n, targetRows: 10 });
    const t = (name: string, n: number, status: TableResult["status"] = "done"): TableResult => ({
      name,
      target: null,
      matchBy: "key",
      matchText: "主键 (id)",
      status,
      counts: counts(n),
      error: null,
      elapsedMs: 1,
      columns: [],
      keyN: 1,
      notCompared: [],
      notes: [],
      filter: null,
    });
    expect(sortTables([t("a", 0), t("b", 5), t("c", 50), t("d", 0, "error"), t("e", 0, "pending")]).map((x) => x.name)).toEqual(["d", "c", "b", "a", "e"]);
  });
});

describe("data diff pairing by hand", () => {
  const side = (database: string) => ({ connId: "c", database, schema: null });

  it("pairs tables and columns, sends and remembers them, and clears them", () => {
    let p = setPairing({}, "people", (x) => ({ ...x, target: "persons" }));
    p = setPairing(p, "people", (x) => pairColumn(x, "mail", "email"));
    p = setPairing(p, "logs", (x) => ({ ...x, key: ["at", "msg"] }));
    expect(pairingOptions(p)).toEqual([
      { name: "people", target: "persons", columns: [{ source: "mail", target: "email" }], key: [], ignore: [], filter: null },
      { name: "logs", target: null, columns: [], key: ["at", "msg"], ignore: [], filter: null },
    ]);

    const choices = { people: { checked: true, ignore: [], filter: "" }, logs: { checked: false, ignore: [], filter: "" } };
    expect(buildOptions(choices, false, p).tables).toEqual([
      { name: "people", target: "persons", columns: [{ source: "mail", target: "email" }], ignore: [], filter: null },
    ]);

    const prefs = toPrefs(side("a"), side("b"), choices, false, null, p);
    expect(prefs.tables).toEqual([
      { name: "people", target: "persons", columns: [{ source: "mail", target: "email" }], ignore: [], filter: null },
      { name: "logs", key: ["at", "msg"], ignore: [], filter: null },
    ]);
    // Next time the same pairs come back.
    expect(restorePairings(prefs)).toEqual(p);

    // Cleared: nothing about pairing is remembered, other settings stay.
    const withFilter = { ...choices, people: { checked: true, ignore: [], filter: "id > 1" } };
    const cleared = toPrefs(side("a"), side("b"), withFilter, false, prefs, {});
    expect(cleared.tables).toEqual([{ name: "people", ignore: [], filter: "id > 1" }]);
    expect(restorePairings(cleared)).toEqual({});
  });

  it("a column pairing is undone by picking nothing; a target column pairs once", () => {
    let p = pairColumn({ target: null, columns: [], key: [] }, "a", "x");
    p = pairColumn(p, "b", "x");
    expect(p.columns).toEqual([{ source: "b", target: "x" }]);
    p = pairColumn(p, "b", null);
    expect(p.columns).toEqual([]);
    expect(setPairing({ t: { target: null, columns: [{ source: "a", target: "x" }], key: [] } }, "t", (x) => pairColumn(x, "a", null))).toEqual({});
  });

  it("offers the target-only tables and the columns without a same-name column", () => {
    const people = {
      ...info("people"),
      target: "persons",
      sourceColumns: ["id", "Name", "mail", "phone"],
      targetColumns: ["id", "name", "email", "tel"],
      columnPairs: [{ source: "phone", target: "tel" }],
    };
    expect(columnChoices(people)).toEqual([
      { source: "mail", paired: null, options: ["email"] },
      { source: "phone", paired: "tel", options: ["email", "tel"] },
    ]);
    const only = { ...info("persons_old"), onlyIn: "target" as const };
    expect(pairableTargets([people, only, { ...info("x"), onlyIn: "source" as const }])).toEqual(["persons_old"]);
  });
});
