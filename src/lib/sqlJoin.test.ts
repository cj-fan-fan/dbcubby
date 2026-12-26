import { describe, expect, it } from "vitest";

import { aliasFor, joinContext, joinTableOptions, onOptions, tablesInSql, type JoinRelation } from "./sqlJoin";

const rel = (from: string, fc: string[], to: string, tc: string[], virtual = false, schema: string | null = null): JoinRelation => ({
  from: { schema, name: from },
  fromColumns: fc,
  to: { schema, name: to },
  toColumns: tc,
  virtual,
});

const RELS: JoinRelation[] = [
  rel("orders", ["customer_id"], "customers", ["id"]),
  rel("order_items", ["order_id"], "orders", ["id"]),
  rel("order_items", ["product_id"], "products", ["id"], true),
  rel("employees", ["manager_id"], "employees", ["id"]),
  rel("shipments", ["order_id", "line_no"], "order_items", ["order_id", "line_no"]),
];

describe("tablesInSql", () => {
  it("reads FROM lists, JOINs and aliases", () => {
    expect(tablesInSql("SELECT * FROM orders o, customers AS c JOIN public.products p ON 1=1 WHERE x")).toEqual([
      { schema: null, name: "orders", alias: "o" },
      { schema: null, name: "customers", alias: "c" },
      { schema: "public", name: "products", alias: "p" },
    ]);
  });

  it("skips strings, comments and keywords as aliases", () => {
    expect(
      tablesInSql("select 'from x' -- from y\n /* join z */ from \"Order Items\" where a = 1 join `t` on"),
    ).toEqual([
      { schema: null, name: "Order Items", alias: null },
      { schema: null, name: "t", alias: null },
    ]);
  });
});

describe("joinContext", () => {
  it("after JOIN: table mode, with the partial word replaced", () => {
    const before = "SELECT * FROM orders o LEFT JOIN cu";
    const ctx = joinContext(before)!;
    expect(ctx.kind).toBe("table");
    expect(ctx.from).toBe(before.length - 2);
    expect(ctx.tables.map((t) => t.name)).toEqual(["orders"]);
  });

  it("after ON: the joined table", () => {
    const ctx = joinContext("SELECT * FROM orders o JOIN customers c ON ")!;
    expect(ctx.kind).toBe("on");
    expect(ctx.joined).toEqual({ schema: null, name: "customers", alias: "c" });
  });

  it("nothing while the keyword is being typed or elsewhere", () => {
    expect(joinContext("SELECT * FROM orders JOIN")).toBeNull();
    expect(joinContext("SELECT * FROM orders WHERE ")).toBeNull();
    expect(joinContext("SELECT * FROM orders o JOIN customers c ON c.id = o.customer_id AND ")).toBeNull();
    // JOIN with nothing before it.
    expect(joinContext("JOIN ")).toBeNull();
  });
});

describe("onOptions", () => {
  it("conditions with the earlier tables, both directions, qualified by alias", () => {
    const ctx = joinContext("SELECT * FROM orders o JOIN order_items oi ON ")!;
    expect(onOptions(ctx, RELS, "ansi", null)).toEqual([{ apply: "oi.order_id = o.id", label: "oi.order_id = o.id", detail: "外键" }]);
    const ctx2 = joinContext("SELECT * FROM order_items JOIN orders o ON ")!;
    expect(onOptions(ctx2, RELS, "ansi", null).map((o) => o.apply)).toEqual(["o.id = order_items.order_id"]);
  });

  it("virtual relations, composite keys and quoting", () => {
    const ctx = joinContext("SELECT * FROM order_items i JOIN products ON ")!;
    expect(onOptions(ctx, RELS, "ansi", null)).toEqual([
      { apply: "products.id = i.product_id", label: "products.id = i.product_id", detail: "虚拟关系" },
    ]);
    const ctx2 = joinContext("SELECT * FROM order_items i JOIN shipments `Order` ON ")!;
    expect(onOptions(ctx2, RELS, "mysql", null).map((o) => o.apply)).toEqual([
      "`Order`.order_id = i.order_id AND `Order`.line_no = i.line_no",
    ]);
  });

  it("self-references", () => {
    const ctx = joinContext("SELECT * FROM employees e JOIN employees m ON ")!;
    expect(onOptions(ctx, RELS, "ansi", null).map((o) => o.apply)).toEqual(["m.manager_id = e.id"]);
  });
});

describe("joinTableOptions", () => {
  it("every related table with an alias and its condition", () => {
    const ctx = joinContext("SELECT * FROM orders o JOIN ")!;
    expect(joinTableOptions(ctx, RELS, "ansi", null).map((o) => o.apply)).toEqual([
      "customers c ON c.id = o.customer_id",
      "order_items oi ON oi.order_id = o.id",
    ]);
  });

  it("aliases never clash; other schemas are written out", () => {
    const rels = [rel("orders", ["customer_id"], "customers", ["id"], false, "sales")];
    const ctx = joinContext("SELECT * FROM sales.orders c JOIN ")!;
    expect(joinTableOptions(ctx, rels, "ansi", "public").map((o) => o.apply)).toEqual([
      "sales.customers c2 ON c2.id = c.customer_id",
    ]);
  });
});

describe("aliasFor", () => {
  it("initials, not keywords, unique", () => {
    expect(aliasFor("order_items", new Set())).toBe("oi");
    expect(aliasFor("customers", new Set(["c"]))).toBe("c2");
    expect(aliasFor("OrderItems", new Set())).toBe("oi");
    expect(aliasFor("as_of", new Set())).toBe("ao");
    expect(aliasFor("on_off", new Set())).toBe("oo");
    expect(aliasFor("only", new Set())).toBe("o");
    expect(aliasFor("in", new Set())).toBe("i");
    expect(aliasFor("auto", new Set())).toBe("a");
    expect(aliasFor("a_s", new Set())).toBe("as1");
  });
});
