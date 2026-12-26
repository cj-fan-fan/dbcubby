import { describe, expect, it } from "vitest";

import { followTargets, keyFilter, linkedColumns, refOf, resultFollow, sameTable } from "./fkJump";
import type { ResultEditInfo, TableLink, TableRef } from "./types";

const link = (
  from: string,
  fc: string[],
  to: string,
  tc: string[],
  { schema = null as string | null, virtual = false } = {},
): TableLink => ({
  from: { schema, name: from },
  fromColumns: fc,
  to: { schema, name: to },
  toColumns: tc,
  virtual,
  name: "",
});

const LINKS = [
  link("orders", ["customer_id"], "customers", ["id"]),
  link("order_items", ["order_id", "line"], "shipments", ["order_id", "line"], { virtual: true }),
];

describe("followTargets", () => {
  const orders = { database: "main", schema: null, name: "orders" };

  it("from a foreign key column to the referenced row", () => {
    const t = followTargets(orders, "sqlite", LINKS, ["id", "customer_id"], ["7", "5"], "customer_id");
    expect(t).toEqual([
      {
        label: "customers（id = 5）",
        direction: "out",
        virtual: false,
        table: { database: "main", schema: null, name: "customers" },
        filter: `"id" = '5'`,
        disabled: null,
      },
    ]);
    expect(followTargets(orders, "sqlite", LINKS, ["id", "customer_id"], ["7", "5"], "id")).toEqual([]);
  });

  it("from a referenced column to the rows pointing at it", () => {
    const customers = { database: "main", schema: null, name: "customers" };
    const t = followTargets(customers, "sqlite", LINKS, ["id", "name"], ["5", "Ann"], "id");
    expect(t.map((x) => [x.label, x.direction, x.filter])).toEqual([["orders.customer_id", "in", `"customer_id" = '5'`]]);
  });

  it("composite and virtual links; NULL and missing columns cannot be followed", () => {
    const items = { database: "shop", schema: null, name: "order_items" };
    const t = followTargets(items, "mysql", LINKS, ["order_id", "line"], ["3", "it's"], "line");
    expect(t[0].filter).toBe("`order_id` = '3' AND `line` = 'it''s'");
    expect(t[0].virtual).toBe(true);
    expect(followTargets(items, "mysql", LINKS, ["order_id", "line"], ["3", null], "order_id")[0].disabled).toBe(
      "值是 NULL，没有对应的行",
    );
    expect(followTargets(items, "mysql", LINKS, ["order_id"], ["3"], "order_id")[0].disabled).toBe("结果里缺少列 line");
  });
});

describe("tables across schemas and databases", () => {
  it("PostgreSQL compares schemas; MySQL a null schema is the tab's database", () => {
    expect(sameTable({ schema: "public", name: "t" }, { database: "d", schema: "public", name: "t" }, "postgres")).toBe(true);
    expect(sameTable({ schema: "sales", name: "t" }, { database: "d", schema: "public", name: "t" }, "postgres")).toBe(false);
    expect(sameTable({ schema: null, name: "t" }, { database: "shop", name: "t" }, "mysql")).toBe(true);
    expect(sameTable({ schema: "shop", name: "t" }, { database: "shop", name: "t" }, "mysql")).toBe(true);
    expect(sameTable({ schema: "other", name: "t" }, { database: "shop", name: "t" }, "mysql")).toBe(false);
    expect(refOf({ schema: "other", name: "t" }, { database: "shop", name: "x" }, "mysql")).toEqual({
      database: "other",
      schema: null,
      name: "t",
    });
    expect(refOf({ schema: "sales", name: "t" }, { database: "d", schema: "public", name: "x" }, "postgres")).toEqual({
      database: "d",
      schema: "sales",
      name: "t",
    });
  });

  it("keyFilter quotes per dialect and refuses binary values", () => {
    expect(keyFilter(["a b"], ["1"], "postgres")).toBe(`"a b" = '1'`);
    expect(keyFilter(["a"], [{ blob: { len: 1, hex: "00" } }], "postgres")).toBeNull();
    expect(linkedColumns({ database: "main", name: "order_items" }, "sqlite", LINKS)).toEqual(new Set(["order_id", "line"]));
  });
});

describe("resultFollow", () => {
  const orders: TableRef = { database: "main", schema: null, name: "orders" };
  const customers: TableRef = { database: "main", schema: null, name: "customers" };
  const source = (table: TableRef, certain: boolean) => ({ table, meta: null, key: [], readOnly: null, certain });
  // SELECT c.id, o.customer_id, o.total, count(*) FROM orders o JOIN customers c …
  const info = (certain: boolean): ResultEditInfo => ({
    sources: [source(orders, certain), source(customers, true)],
    columns: [
      { source: 1, column: "id", readOnly: null },
      { source: 0, column: "customer_id", readOnly: null },
      { source: 0, column: "total", readOnly: null },
      { source: null, column: null, readOnly: "表达式" },
    ],
    rows: false,
    readOnly: null,
  });

  it("marks foreign key columns of certain sources and builds targets from that source's columns", () => {
    const f = resultFollow(info(true), "sqlite", () => LINKS);
    expect([...f.columns]).toEqual([1]);
    const t = f.targets(["9", "5", "12.50", "3"], 1);
    expect(t.map((x) => [x.direction, x.label, x.filter])).toEqual([["out", "customers（id = 5）", `"id" = '5'`]]);
    // customers.id is referenced: rows pointing at it, from the other source.
    expect(f.targets(["9", "5", "12.50", "3"], 0).map((x) => [x.direction, x.filter])).toEqual([
      ["in", `"customer_id" = '9'`],
    ]);
  });

  it("does not guess: uncertain origins, expressions and missing links lead nowhere", () => {
    const f = resultFollow(info(false), "sqlite", () => LINKS);
    expect(f.columns.size).toBe(0);
    expect(f.targets(["9", "5", "12.50", "3"], 1)).toEqual([]);
    expect(f.targets(["9", "5", "12.50", "3"], 3)).toEqual([]);
    const none = resultFollow(info(true), "sqlite", () => undefined);
    expect(none.columns.size).toBe(0);
    expect(none.targets(["9", "5", "12.50", "3"], 1)).toEqual([]);
  });
});
