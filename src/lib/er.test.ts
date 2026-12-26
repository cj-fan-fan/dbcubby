import { describe, expect, it } from "vitest";

import {
  boxSize,
  cardinalityText,
  DEFAULT_OPTIONS,
  type ErColumn,
  type ErModel,
  type ErTable,
  fitWidth,
  linkDirection,
  mermaid,
  neighbourhood,
  type Relation,
  shortType,
  shownColumns,
  signature,
  suggestions,
  tableId,
  tableLabel,
  tableRef,
  textWidth,
  toVirtual,
  viewOf,
  type VirtualRelation,
  virtualRelations,
} from "./er";
import { bounds, groupFrames, layoutEr, type LNode } from "./erLayout";
import { chooseSides } from "./erRoute";

function col(name: string, dataType = "integer", p: Partial<ErColumn> = {}): ErColumn {
  return { name, dataType, nullable: true, pk: false, fk: false, unique: false, ...p };
}

function table(name: string, columns: ErColumn[], p: Partial<ErTable> = {}): ErTable {
  return { schema: "public", name, columns, primaryKey: columns.filter((c) => c.pk).map((c) => c.name), uniques: [], external: false, ...p };
}

function rel(name: string, from: string, fromColumns: string[], to: string, toColumns: string[], p: Partial<Relation> = {}): Relation {
  return {
    id: `fk:public.${from}:${name}`,
    name,
    from: { schema: "public", name: from },
    fromColumns,
    to: { schema: "public", name: to },
    toColumns,
    onUpdate: "noAction",
    onDelete: "noAction",
    oneToOne: false,
    optional: false,
    inferred: false,
    ...p,
  };
}

function model(): ErModel {
  return {
    kind: "postgres",
    database: "shop",
    schema: "public",
    tables: [
      table("customers", [col("id", "bigint", { pk: true, nullable: false }), col("email", "character varying(120)", { unique: true, comment: "登录\"邮箱\"" }), col("name", "text")], {
        comment: "客户",
      }),
      table("orders", [col("id", "bigint", { pk: true, nullable: false }), col("customer_id", "bigint", { fk: true, nullable: false }), col("note", "text")]),
      table("profiles", [col("id", "integer", { pk: true }), col("customer_id", "bigint", { fk: true, unique: true })]),
      table("categories", [col("id", "integer", { pk: true }), col("parent_id", "integer", { fk: true })]),
      table("products", [col("id", "integer", { pk: true }), col("category_id", "integer")]),
      table("shipments", [col("order_id", "bigint", { pk: true, fk: true }), col("seq", "integer", { pk: true })]),
      table("shipment_events", [col("id", "integer", { pk: true }), col("order_id", "bigint", { fk: true }), col("seq", "integer", { fk: true })]),
      table("audit_log", [col("id", "integer", { pk: true }), col("at", "timestamp with time zone")]),
      table("regions", [col("id", "integer", { pk: true })], { schema: "geo", external: true }),
    ],
    relations: [
      rel("fk_orders_customer", "orders", ["customer_id"], "customers", ["id"], { onDelete: "cascade" }),
      rel("fk_profile_customer", "profiles", ["customer_id"], "customers", ["id"], { oneToOne: true, optional: true }),
      rel("fk_category_parent", "categories", ["parent_id"], "categories", ["id"], { optional: true }),
      rel("fk_shipment_order", "shipments", ["order_id"], "orders", ["id"]),
      rel("fk_events_shipment", "shipment_events", ["order_id", "seq"], "shipments", ["order_id", "seq"], { optional: true }),
    ],
    inferred: [
      rel("", "products", ["category_id"], "categories", ["id"], { id: "inferred:public.products.category_id", inferred: true }),
    ],
    notes: [],
    elapsedMs: 3,
  };
}

describe("views", () => {
  it("adds guessed relations only when asked", () => {
    const m = model();
    expect(viewOf(m, DEFAULT_OPTIONS, null).relations).toHaveLength(5);
    expect(viewOf(m, { ...DEFAULT_OPTIONS, inferred: true }, null).relations).toHaveLength(6);
  });

  it("hides tables without relations", () => {
    const m = model();
    const v = viewOf(m, { ...DEFAULT_OPTIONS, hideIsolated: true }, null);
    expect(v.tables.map((t) => t.name)).not.toContain("audit_log");
    // products has only a guessed relation: hidden unless guesses are drawn.
    expect(v.tables.map((t) => t.name)).not.toContain("products");
    expect(v.hiddenIsolated).toBe(3);
    const w = viewOf(m, { ...DEFAULT_OPTIONS, hideIsolated: true, inferred: true }, null);
    expect(w.tables.map((t) => t.name)).toContain("products");
  });

  it("centres on a table, one or more steps out", () => {
    const m = model();
    const one = viewOf(m, { ...DEFAULT_OPTIONS, depth: 1 }, "public.orders");
    expect(one.tables.map((t) => t.name).sort()).toEqual(["customers", "orders", "shipments"]);
    expect(one.relations.map((r) => r.name).sort()).toEqual(["fk_orders_customer", "fk_shipment_order"]);
    const two = viewOf(m, { ...DEFAULT_OPTIONS, depth: 2 }, "public.orders");
    expect(two.tables.map((t) => t.name).sort()).toEqual(["customers", "orders", "profiles", "shipment_events", "shipments"]);
    expect(viewOf(m, DEFAULT_OPTIONS, "public.gone").missingFocus).toBe(true);
    // A self reference does not leave the table.
    expect([...neighbourhood(m.relations, "public.categories", 3)]).toEqual(["public.categories"]);
  });

  it("shows keys only in keys mode", () => {
    const m = model();
    const shipments = m.tables.find((t) => t.name === "shipments")!;
    expect(shownColumns(shipments, "keys", undefined).map((c) => c.name)).toEqual(["order_id", "seq"]);
    const customers = m.tables[0];
    expect(shownColumns(customers, "keys", undefined).map((c) => c.name)).toEqual(["id", "email"]);
    expect(shownColumns(customers, "names", undefined)).toEqual([]);
    expect(shownColumns(customers, "all", undefined)).toHaveLength(3);
    // A referenced column that is no key is still shown.
    expect(shownColumns(customers, "keys", new Set(["name"])).map((c) => c.name)).toEqual(["id", "email", "name"]);
  });

  it("labels and addresses tables", () => {
    const m = model();
    expect(tableLabel(m, { schema: "public", name: "orders" }, false)).toBe("orders");
    expect(tableLabel(m, { schema: "geo", name: "regions" }, false)).toBe("geo.regions");
    expect(tableLabel(m, { schema: "public", name: "orders" }, true)).toBe("public.orders");
    expect(tableRef(m, { schema: "geo", name: "regions" })).toEqual({ database: "shop", schema: "geo", name: "regions" });
    const my = { kind: "mysql" as const, database: "shop" };
    expect(tableRef(my, { schema: null, name: "orders" })).toEqual({ database: "shop", schema: null, name: "orders" });
    expect(tableRef(my, { schema: "inventory", name: "bins" })).toEqual({ database: "inventory", schema: null, name: "bins" });
    expect(tableId({ schema: null, name: "t" })).toBe("t");
  });

  it("words cardinality", () => {
    expect(cardinalityText({ oneToOne: false, optional: false })).toContain("一对多");
    expect(cardinalityText({ oneToOne: true, optional: true })).toContain("一对一");
    expect(cardinalityText({ oneToOne: true, optional: true })).toContain("可选");
  });
});

describe("box geometry", () => {
  it("fits the widest line, within limits", () => {
    const narrow = boxSize("t", [col("id")]);
    expect(narrow.w).toBe(150);
    expect(narrow.h).toBe(30 + 20 + 6);
    const wide = boxSize("a_rather_long_table_name", [col("a_column_with_a_long_name", "character varying(255)")]);
    expect(wide.w).toBeGreaterThan(narrow.w);
    expect(wide.w).toBeLessThanOrEqual(360);
    expect(boxSize("t", []).h).toBe(30);
    expect(textWidth("中文", 12)).toBe(24);
    expect(fitWidth("abcdefghijklmnopqrstuvwxyz", 60, (s) => textWidth(s, 12))).toMatch(/…$/);
    expect(shortType("timestamp(3) with time zone")).toBe("timestamptz(3)");
    expect(shortType("character varying(40)")).toBe("varchar(40)");
  });
});

describe("mermaid", () => {
  it("writes entities, keys, comments and crow's feet", () => {
    const m = model();
    const v = viewOf(m, { ...DEFAULT_OPTIONS, inferred: true }, null);
    const text = mermaid(v, { mode: "all", label: (t) => tableLabel(m, t, false), title: "shop · public" });
    const lines = text.split("\n");
    expect(lines[0]).toBe("%% shop · public");
    expect(lines[1]).toBe("erDiagram");
    expect(text).toContain("    customers {\n        bigint id PK\n        varchar(120) email UK \"登录'邮箱'\"\n        text name\n    }");
    // Mandatory one-to-many; optional one-to-one; self reference; composite; guessed (dashed).
    expect(text).toContain('    customers ||--o{ orders : "fk_orders_customer"');
    expect(text).toContain('    customers |o--o| profiles : "fk_profile_customer"');
    expect(text).toContain('    categories |o--o{ categories : "fk_category_parent"');
    expect(text).toContain('    shipments |o--o{ shipment_events : "fk_events_shipment"');
    expect(text).toContain('    categories ||..o{ products : "推断：category_id"');
    expect(text).toContain("        integer category_id FK");
    // A schema-qualified name gets an id and keeps its label.
    expect(text).toContain('    geo_regions["geo.regions"] {');
    expect(text.endsWith("\n")).toBe(true);
  });

  it("keys mode lists key columns; names mode still lists every column", () => {
    const m = model();
    const v = viewOf(m, DEFAULT_OPTIONS, null);
    const keys = mermaid(v, { mode: "keys", label: (t) => t.name });
    expect(keys).not.toContain("text note");
    expect(keys).toContain("bigint customer_id FK");
    const names = mermaid(v, { mode: "names", label: (t) => t.name });
    expect(names).toContain("text note");
  });

  it("makes identifiers Mermaid accepts", () => {
    const m: ErModel = {
      ...model(),
      tables: [
        table("订单", [col("编号", "integer", { pk: true }), col("2nd", "numeric(10,2)")]),
        table("order items", [col("id", "")]),
        table("Order_Items", [col("id", "int"), col("total", "DECIMAL(12, 2)")]),
      ],
      relations: [],
      inferred: [],
    };
    const text = mermaid(viewOf(m, DEFAULT_OPTIONS, null), { mode: "all", label: (t) => t.name });
    expect(text).toContain('t___["订单"] {');
    expect(text).toContain('integer t___ PK "编号"');
    expect(text).toContain('numeric(10_2) t_2nd "2nd"');
    expect(text).toContain('order_items["order items"] {');
    expect(text).toContain("any id");
    expect(text).toContain("DECIMAL(12_2) total");
    // Ids differ even when only their case would.
    expect(text).toContain('Order_Items_2["Order_Items"] {');
  });
});

describe("layout", () => {
  function nodes(n: number, group = ""): LNode[] {
    return Array.from({ length: n }, (_, i) => ({ id: `t${String(i).padStart(3, "0")}`, group, w: 180 + (i % 5) * 20, h: 56 + (i % 7) * 20 }));
  }

  function overlaps(ns: LNode[], pos: Map<string, { x: number; y: number }>): number {
    let count = 0;
    for (let i = 0; i < ns.length; i++) {
      for (let j = i + 1; j < ns.length; j++) {
        const a = pos.get(ns[i].id)!;
        const b = pos.get(ns[j].id)!;
        if (a.x < b.x + ns[j].w && b.x < a.x + ns[i].w && a.y < b.y + ns[j].h && b.y < a.y + ns[i].h) count++;
      }
    }
    return count;
  }

  it("is deterministic and puts referenced tables left of the tables that reference them", () => {
    const ns: LNode[] = [
      { id: "customers", group: "", w: 200, h: 100 },
      { id: "orders", group: "", w: 200, h: 120 },
      { id: "order_items", group: "", w: 200, h: 100 },
      { id: "products", group: "", w: 200, h: 100 },
      { id: "audit", group: "", w: 160, h: 60 },
    ];
    const es = [
      { from: "orders", to: "customers" },
      { from: "order_items", to: "orders" },
      { from: "order_items", to: "products" },
    ];
    const a = layoutEr(ns, es);
    const b = layoutEr([...ns].reverse(), [...es].reverse());
    expect([...a.pos.entries()].sort()).toEqual([...b.pos.entries()].sort());
    expect(a.pos.get("customers")!.x).toBeLessThan(a.pos.get("orders")!.x);
    expect(a.pos.get("orders")!.x).toBeLessThan(a.pos.get("order_items")!.x);
    expect(a.pos.get("products")!.x).toBeLessThan(a.pos.get("order_items")!.x);
    // The table without relations goes below the connected ones.
    expect(a.pos.get("audit")!.y).toBeGreaterThan(Math.max(...["customers", "orders", "order_items", "products"].map((id) => a.pos.get(id)!.y)));
    expect(overlaps(ns, a.pos)).toBe(0);
  });

  it("survives cycles and self references", () => {
    const ns = nodes(4);
    const es = [
      { from: "t000", to: "t001" },
      { from: "t001", to: "t002" },
      { from: "t002", to: "t000" },
      { from: "t003", to: "t003" },
    ];
    const r = layoutEr(ns, es);
    expect(r.pos.size).toBe(4);
    expect(overlaps(ns, r.pos)).toBe(0);
    expect(layoutEr(ns, es)).toEqual(r);
  });

  it("frames groups and keeps them apart", () => {
    const ns = [...nodes(6, "public"), ...nodes(3, "geo").map((n) => ({ ...n, id: `geo.${n.id}` }))];
    const es = [
      { from: "t001", to: "t000" },
      { from: "t002", to: "t000" },
      { from: "geo.t001", to: "geo.t000" },
      { from: "t003", to: "geo.t000" },
    ];
    const r = layoutEr(ns, es, ["public"]);
    expect(overlaps(ns, r.pos)).toBe(0);
    const frames = groupFrames(ns, r.pos);
    expect(frames.map((f) => f.group)).toEqual(["geo", "public"]);
    const [g, p] = frames.map((f) => f.rect);
    const apart = g.x >= p.x + p.w || p.x >= g.x + g.w || g.y >= p.y + p.h || p.y >= g.y + g.h;
    expect(apart).toBe(true);
    // One group: no frame.
    expect(groupFrames(nodes(3), layoutEr(nodes(3), []).pos)).toEqual([]);
  });

  it("lays out 300 tables quickly, without overlaps, in a sensible shape", () => {
    const ns = nodes(300);
    const es = [];
    for (let i = 1; i < 300; i++) es.push({ from: ns[i].id, to: ns[Math.floor((i - 1) / 2)].id });
    for (let i = 11; i < 300; i += 3) es.push({ from: ns[i].id, to: ns[i - 7].id });
    const started = performance.now();
    const r = layoutEr(ns, es);
    const ms = performance.now() - started;
    expect(ms).toBeLessThan(250);
    expect(overlaps(ns, r.pos)).toBe(0);
    // Wide hubs are split into several columns: neither a strip nor a tower.
    expect(r.width / r.height).toBeGreaterThan(0.3);
    expect(r.width / r.height).toBeLessThan(4);
    expect(layoutEr(ns, es)).toEqual(r);
  });
});

describe("edges", () => {
  const box = (x: number, y: number) => ({ id: `${x},${y}`, x, y, w: 200, h: 100 });

  it("joins facing sides, or loops on one side", () => {
    expect(chooseSides(box(0, 0), box(400, 0), false)).toEqual([1, -1]);
    expect(chooseSides(box(400, 0), box(0, 0), false)).toEqual([-1, 1]);
    // Same column: both on the right (or both on the left).
    expect(chooseSides(box(0, 0), box(20, 300), false)).toEqual([1, 1]);
    expect(chooseSides(box(20, 0), box(0, 300), false)).toEqual([-1, -1]);
    expect(chooseSides(box(0, 0), box(0, 0), true)).toEqual([1, 1]);
    expect(bounds([box(0, 0), box(400, 300)])).toEqual({ x: 0, y: 0, w: 600, h: 400 });
  });
});

describe("virtual relations", () => {
  const vr = (id: string, from: string, fromColumns: string[], to: string, toColumns: string[], note = "", schema = "public"): VirtualRelation => ({
    id,
    from: { schema, name: from },
    fromColumns,
    to: { schema, name: to },
    toColumns,
    note,
  });

  it("signs a link the same way whatever its id", () => {
    const a = vr("v:1", "products", ["category_id"], "categories", ["id"]);
    expect(signature(a)).toBe("public.products(category_id)>public.categories(id)");
    const b: VirtualRelation = { ...a, id: "v:2", note: "x" };
    expect(signature(b)).toBe(signature(a));
    expect(signature(vr("", "shipment_events", ["order_id", "seq"], "shipments", ["order_id", "seq"]))).toBe(
      "public.shipment_events(order_id,seq)>public.shipments(order_id,seq)",
    );
    expect(signature(toVirtual(model().inferred[0]))).toBe(signature(a));
  });

  it("draws virtual relations with their cardinality, and lists the stale ones apart", () => {
    const m = model();
    const { relations, stale } = virtualRelations(m, {
      relations: [
        vr("v:1", "products", ["category_id"], "categories", ["id"], "旧系统"),
        vr("v:2", "profiles", ["customer_id"], "customers", ["id"]),
        vr("v:3", "orders", ["id"], "customers", ["id"]),
        vr("v:4", "gone", ["x_id"], "customers", ["id"]),
        vr("v:5", "orders", ["missing"], "customers", ["id"]),
        // Another schema while one schema is shown: not ours, not stale.
        vr("v:6", "towns", ["region_id"], "regions", ["id"], "", "geo"),
      ],
      dismissed: [],
    });
    expect(relations.map((r) => r.id)).toEqual(["v:1", "v:2", "v:3"]);
    expect(relations.every((r) => r.virtual && !r.inferred)).toBe(true);
    expect(relations[0]).toMatchObject({ note: "旧系统", oneToOne: false, optional: true });
    // A unique column: one-to-one. A primary key column that cannot be null: mandatory.
    expect(relations[1]).toMatchObject({ oneToOne: true, optional: true });
    expect(relations[2]).toMatchObject({ oneToOne: true, optional: false });
    expect(stale.map((s) => [s.rel.id, s.reason])).toEqual([
      ["v:4", "表 public.gone 不在了"],
      ["v:5", "public.orders 没有列 missing"],
    ]);
    // The whole database shown: a link to a missing schema is stale.
    expect(virtualRelations({ ...m, schema: null }, { relations: [vr("v:6", "towns", ["region_id"], "regions", ["id"], "", "geo")], dismissed: [] }).stale).toHaveLength(1);
  });

  it("suggests only what is neither confirmed nor dismissed", () => {
    const m = model();
    const second = rel("", "audit_log", ["id"], "customers", ["id"], { id: "inferred:public.audit_log.id", inferred: true });
    m.inferred = [...m.inferred, second];
    expect(suggestions(m, null)).toHaveLength(2);
    const confirmed = { relations: [vr("v:1", "products", ["category_id"], "categories", ["id"])], dismissed: [] };
    expect(suggestions(m, confirmed).map((r) => r.id)).toEqual([second.id]);
    expect(suggestions(m, { relations: [], dismissed: [signature(second)] }).map((r) => r.id)).toEqual([m.inferred[0].id]);
    expect(suggestions(m, { relations: confirmed.relations, dismissed: [signature(second)] })).toEqual([]);
  });

  it("puts virtual relations in the view, and suggestions only when asked", () => {
    const m = model();
    const virtual = virtualRelations(m, { relations: [vr("v:1", "audit_log", ["id"], "customers", ["id"])], dismissed: [] }).relations;
    const extra = { virtual, suggested: suggestions(m, null) };
    const plain = viewOf(m, DEFAULT_OPTIONS, null, extra);
    expect(plain.relations.filter((r) => r.virtual).map((r) => r.id)).toEqual(["v:1"]);
    expect(plain.relations.some((r) => r.inferred)).toBe(false);
    expect(viewOf(m, { ...DEFAULT_OPTIONS, inferred: true }, null, extra).relations.some((r) => r.inferred)).toBe(true);
    // A virtual relation links audit_log, so it is no longer isolated.
    const hidden = viewOf(m, { ...DEFAULT_OPTIONS, hideIsolated: true }, null, extra);
    expect(hidden.tables.some((t) => t.name === "audit_log")).toBe(true);
  });

  it("points a dragged link at the key side", () => {
    const m = model();
    const orders = { table: "public.orders", column: "customer_id" };
    const customers = { table: "public.customers", column: "id" };
    expect(linkDirection(m, orders, customers)).toBe("asDragged");
    expect(linkDirection(m, customers, orders)).toBe("swapped");
    // Unique column as the target; two plain columns as dragged.
    expect(linkDirection(m, { table: "public.customers", column: "email" }, { table: "public.orders", column: "note" })).toBe("swapped");
    expect(linkDirection(m, { table: "public.orders", column: "note" }, { table: "public.customers", column: "name" })).toBe("asDragged");
    // Both keys: as dragged.
    expect(linkDirection(m, customers, { table: "public.orders", column: "id" })).toBe("asDragged");
  });

  it("writes virtual relations to Mermaid as dashed lines with their note", () => {
    const m = model();
    const virtual = virtualRelations(m, {
      relations: [vr("v:1", "audit_log", ["id"], "customers", ["id"], "审计记录对应客户"), vr("v:2", "products", ["category_id"], "categories", ["id"])],
      dismissed: [],
    }).relations;
    const v = viewOf(m, DEFAULT_OPTIONS, null, { virtual, suggested: [] });
    const text = mermaid(v, { mode: "all", label: (t) => tableLabel(m, t, false) });
    expect(text).toContain('    customers |o..o| audit_log : "虚拟：审计记录对应客户"');
    expect(text).toContain('    categories |o..o{ products : "虚拟：category_id"');
  });
});
