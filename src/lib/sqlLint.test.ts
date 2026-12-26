import { describe, expect, it } from "vitest";

import type { Dialect } from "./sql";
import { type LintContext, type LintRule, type LintTable, lintStatement } from "./sqlLint";

const col = (name: string, dataType = "integer", nullable = true, extra: { pk?: boolean; unique?: boolean } = {}) => ({
  name,
  dataType,
  nullable,
  ...extra,
});

const TABLES: LintTable[] = [
  {
    schema: "public",
    name: "customers",
    rows: 5_000,
    columns: [col("id", "integer", false, { pk: true }), col("name", "text"), col("region", "text"), col("email", "text", true, { unique: true })],
    primaryKey: ["id"],
    uniques: [["email"]],
  },
  {
    schema: "public",
    name: "orders",
    rows: 2_000_000,
    columns: [
      col("id", "integer", false, { pk: true }),
      col("customer_id", "integer", true),
      col("amount", "numeric", false),
      col("created_at", "timestamp with time zone", false),
      col("placed_on", "timestamp without time zone", false),
      col("day", "date", false),
      col("status", "text", false),
    ],
    primaryKey: ["id"],
    uniques: [],
  },
  {
    schema: "public",
    name: "order_items",
    rows: 6_000_000,
    // As describe_table / the ER model return it: every column of a composite key is marked pk.
    columns: [col("order_id", "integer", false, { pk: true }), col("line", "integer", false, { pk: true }), col("sku", "text", false), col("qty", "integer", false)],
    primaryKey: ["order_id", "line"],
    uniques: [],
  },
  {
    schema: "public",
    name: "blocked",
    rows: 10,
    columns: [col("customer_id", "integer", true), col("cid", "integer", false)],
    primaryKey: [],
    uniques: [],
  },
  {
    schema: "public",
    name: "profiles",
    rows: 5_000,
    columns: [col("customer_id", "integer", false), col("bio", "text")],
    primaryKey: [],
    uniques: [],
  },
];

function ctx(dialect: Dialect = "postgres", sqlMode: string | null = null): LintContext {
  return {
    dialect,
    tables: dialect === "mysql" ? TABLES.map((t) => ({ ...t, schema: null })) : TABLES,
    links: [
      { from: "public.orders", fromColumns: ["customer_id"], to: "public.customers", toColumns: ["id"], isVirtual: false },
      // Virtual relation: each customer has one profile.
      { from: "public.customers", fromColumns: ["id"], to: "public.profiles", toColumns: ["customer_id"], isVirtual: true },
    ],
    sqlMode,
    bigTableRows: 100_000,
  };
}

function rules(sql: string, c = ctx()): LintRule[] {
  return lintStatement(sql, 0, c).map((f) => f.rule);
}

function find(sql: string, rule: LintRule, c = ctx()) {
  return lintStatement(sql, 0, c).find((f) => f.rule === rule);
}

describe("JOIN fan-out", () => {
  it("flags a join on a non-unique column, and warns with aggregates", () => {
    const f = find("SELECT c.name FROM customers c JOIN orders o ON o.customer_id = c.id WHERE c.id = 1", "join_fanout");
    expect(f?.level).toBe("info");
    const g = find("SELECT c.region, SUM(c.id) FROM customers c JOIN orders o ON o.customer_id = c.id GROUP BY c.region", "join_fanout");
    expect(g?.level).toBe("warn");
    expect(g?.message).toContain("orders");
    // Composite key only partly covered.
    expect(rules("SELECT o.id FROM orders o JOIN order_items i ON i.order_id = o.id WHERE o.id = 3")).toContain("join_fanout");
    // USING on a non-unique column.
    expect(rules("SELECT b.cid FROM blocked b JOIN orders USING (customer_id) LIMIT 5")).toContain("join_fanout");
  });

  it("does not flag joins to a key, a unique column, a composite key or a virtual one-side", () => {
    expect(rules("SELECT o.id, c.name FROM orders o JOIN customers c ON c.id = o.customer_id WHERE o.id = 1")).not.toContain("join_fanout");
    expect(rules("SELECT o.id, c.name FROM orders o JOIN customers c ON o.customer_id = c.id LIMIT 1")).not.toContain("join_fanout");
    expect(rules("SELECT * FROM blocked b LEFT JOIN customers c ON c.email = b.cid::text LIMIT 1")).not.toContain("join_fanout");
    expect(
      rules("SELECT * FROM orders o JOIN order_items i ON i.order_id = o.id AND i.line = 1 WHERE o.id = 2"),
    ).not.toContain("join_fanout");
    expect(rules("SELECT c.name, p.bio FROM customers c JOIN profiles p ON p.customer_id = c.id LIMIT 3")).not.toContain("join_fanout");
    expect(rules("SELECT * FROM customers c CROSS JOIN blocked b LIMIT 3")).not.toContain("join_fanout");
    // Unknown table: nothing to say.
    expect(rules("SELECT * FROM customers c JOIN nowhere n ON n.cid = c.id LIMIT 3")).not.toContain("join_fanout");
    // Grouped per customer, aggregating only the many side: one row per group, nothing inflated.
    expect(
      rules("SELECT c.id, c.name, count(o.id) AS n FROM customers c LEFT JOIN orders o ON o.customer_id = c.id GROUP BY c.id, c.name"),
    ).not.toContain("join_fanout");
    expect(rules("SELECT c.name, max(o.id) FROM customers c JOIN orders o ON o.customer_id = c.id GROUP BY c.name")).not.toContain(
      "join_fanout",
    );
    // COUNT(*) and the one side's columns are still multiplied.
    expect(rules("SELECT c.region, count(*) FROM customers c JOIN orders o ON o.customer_id = c.id GROUP BY c.region")).toContain(
      "join_fanout",
    );
  });
});

describe("= NULL", () => {
  it("flags = NULL and <> NULL in conditions", () => {
    expect(rules("SELECT * FROM customers WHERE email = NULL")).toContain("eq_null");
    expect(rules("SELECT * FROM customers WHERE NULL <> email")).toContain("eq_null");
    expect(rules("DELETE FROM customers WHERE email != NULL")).toContain("eq_null");
    expect(rules("UPDATE customers SET name = 'x' WHERE email = NULL")).toContain("eq_null");
  });

  it("leaves IS NULL and assignments alone", () => {
    expect(rules("SELECT * FROM customers WHERE email IS NULL")).not.toContain("eq_null");
    expect(rules("SELECT * FROM customers WHERE email IS NOT NULL")).not.toContain("eq_null");
    expect(rules("UPDATE customers SET email = NULL WHERE id = 3")).not.toContain("eq_null");
    expect(rules("UPDATE customers SET email = NULL, name = NULL WHERE id = 3")).not.toContain("eq_null");
    expect(rules("INSERT INTO t (a) VALUES (1) ON DUPLICATE KEY UPDATE a = NULL", ctx("mysql"))).not.toContain("eq_null");
    expect(rules("SELECT * FROM customers WHERE name = 'NULL'")).not.toContain("eq_null");
  });
});

describe("NOT IN (subquery)", () => {
  it("flags a nullable column", () => {
    const f = find("SELECT * FROM customers WHERE id NOT IN (SELECT customer_id FROM blocked)", "not_in_null");
    expect(f?.level).toBe("warn");
    expect(f?.detail).toContain("NOT EXISTS");
  });

  it("does not flag NOT NULL columns, guarded subqueries or IN", () => {
    expect(rules("SELECT * FROM customers WHERE id NOT IN (SELECT cid FROM blocked)")).not.toContain("not_in_null");
    expect(rules("SELECT * FROM customers WHERE id NOT IN (SELECT customer_id FROM blocked WHERE customer_id IS NOT NULL)")).not.toContain(
      "not_in_null",
    );
    expect(rules("SELECT * FROM customers WHERE id IN (SELECT customer_id FROM blocked)")).not.toContain("not_in_null");
    expect(rules("SELECT * FROM customers WHERE id NOT IN (1, 2, NULL)")).not.toContain("not_in_null");
    expect(rules("SELECT * FROM customers WHERE id NOT IN (SELECT id FROM orders)")).not.toContain("not_in_null");
  });
});

describe("UPDATE / DELETE without WHERE", () => {
  it("flags them as dangerous", () => {
    expect(find("DELETE FROM orders", "no_where")?.level).toBe("danger");
    expect(rules("UPDATE orders SET status = 'x'")).toContain("no_where");
  });
  it("leaves filtered ones alone", () => {
    expect(rules("DELETE FROM orders WHERE id = 1")).not.toContain("no_where");
    expect(rules("UPDATE orders SET status = 'x' WHERE id = 1")).not.toContain("no_where");
  });
});

describe("GROUP BY without ONLY_FULL_GROUP_BY (MySQL)", () => {
  const loose = ctx("mysql", "STRICT_TRANS_TABLES,NO_ENGINE_SUBSTITUTION");
  it("flags a bare column that is not grouped", () => {
    const f = find("SELECT region, name, COUNT(*) FROM customers GROUP BY region", "group_by", loose);
    expect(f?.message).toContain("name");
  });
  it("is quiet when the mode is on, unknown, or the column is grouped / determined by the key", () => {
    expect(rules("SELECT region, name, COUNT(*) FROM customers GROUP BY region", ctx("mysql", "ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES"))).not.toContain(
      "group_by",
    );
    expect(rules("SELECT region, name, COUNT(*) FROM customers GROUP BY region", ctx("mysql", null))).not.toContain("group_by");
    expect(rules("SELECT region, COUNT(*) AS n FROM customers GROUP BY region", loose)).not.toContain("group_by");
    expect(rules("SELECT c.id, c.name, COUNT(o.id) FROM customers c LEFT JOIN orders o ON o.customer_id = c.id GROUP BY c.id", loose)).not.toContain(
      "group_by",
    );
    expect(rules("SELECT region, MAX(name) FROM customers GROUP BY region", loose)).not.toContain("group_by");
    expect(rules("SELECT region, name, COUNT(*) FROM customers GROUP BY region", ctx("postgres", "x"))).not.toContain("group_by");
  });
});

describe("BETWEEN with dates on a timestamp", () => {
  it("flags a date-only upper bound on a timestamp column", () => {
    const f = find("SELECT * FROM orders WHERE placed_on BETWEEN '2024-01-01' AND '2024-01-31' LIMIT 10", "between_date");
    expect(f?.level).toBe("warn");
    expect(rules("SELECT * FROM orders WHERE placed_on BETWEEN '2024-01-01' AND '2024-01-31'", ctx("mysql"))).toContain("between_date");
  });
  it("leaves date columns and full timestamps alone", () => {
    expect(rules("SELECT * FROM orders WHERE day BETWEEN '2024-01-01' AND '2024-01-31' LIMIT 10")).not.toContain("between_date");
    expect(rules("SELECT * FROM orders WHERE placed_on BETWEEN '2024-01-01' AND '2024-01-31 23:59:59' LIMIT 10")).not.toContain(
      "between_date",
    );
    expect(rules("SELECT * FROM orders WHERE placed_on >= '2024-01-01' AND placed_on < '2024-02-01' LIMIT 10")).not.toContain(
      "between_date",
    );
  });
});

describe("time zone literals (PostgreSQL)", () => {
  it("flags a literal without a zone against timestamptz", () => {
    expect(find("SELECT * FROM orders WHERE created_at >= '2024-01-01 08:00' LIMIT 5", "tz_literal")?.level).toBe("info");
    expect(rules("SELECT * FROM orders WHERE '2024-01-01' < created_at LIMIT 5")).toContain("tz_literal");
  });
  it("leaves zoned literals and plain timestamps alone", () => {
    expect(rules("SELECT * FROM orders WHERE created_at >= '2024-01-01 08:00+08' LIMIT 5")).not.toContain("tz_literal");
    expect(rules("SELECT * FROM orders WHERE created_at >= '2024-01-01T00:00:00Z' LIMIT 5")).not.toContain("tz_literal");
    expect(rules("SELECT * FROM orders WHERE placed_on >= '2024-01-01' LIMIT 5")).not.toContain("tz_literal");
    expect(rules("SELECT * FROM orders WHERE created_at >= now() - interval '1 day' LIMIT 5")).not.toContain("tz_literal");
  });
});

describe("big table without WHERE or LIMIT", () => {
  it("flags reading a whole big table", () => {
    expect(find("SELECT * FROM orders", "big_table")?.level).toBe("info");
    expect(rules("SELECT o.id, c.name FROM orders o JOIN customers c ON c.id = o.customer_id")).toContain("big_table");
  });
  it("leaves small tables, filters, limits and aggregates alone", () => {
    expect(rules("SELECT * FROM customers")).not.toContain("big_table");
    expect(rules("SELECT * FROM orders WHERE id = 1")).not.toContain("big_table");
    expect(rules("SELECT * FROM orders LIMIT 100")).not.toContain("big_table");
    expect(rules("SELECT * FROM orders FETCH FIRST 10 ROWS ONLY")).not.toContain("big_table");
    expect(rules("SELECT COUNT(*) FROM orders")).not.toContain("big_table");
    expect(rules("SELECT status, COUNT(*) FROM orders GROUP BY status")).not.toContain("big_table");
    expect(
      lintStatement("SELECT * FROM orders", 0, { ...ctx(), bigTableRows: 10_000_000 }).map((f) => f.rule),
    ).not.toContain("big_table");
  });
});

describe("shape", () => {
  it("positions are in the document and nested queries are checked", () => {
    const sql = "SELECT * FROM customers WHERE email = NULL";
    const [f] = lintStatement(sql, 100, ctx());
    expect(f.from).toBe(100 + sql.indexOf("="));
    expect(rules("WITH x AS (SELECT * FROM customers WHERE email = NULL) SELECT * FROM x")).toContain("eq_null");
    expect(
      rules("SELECT * FROM (SELECT c.region, SUM(c.id) s FROM customers c JOIN orders o ON o.customer_id = c.id GROUP BY 1) t"),
    ).toContain("join_fanout");
    expect(rules("SELECT 1 UNION ALL SELECT * FROM orders")).toEqual(["big_table"]);
    expect(rules("SELECT 1 UNION ALL SELECT * FROM orders LIMIT 5")).toEqual([]);
  });

  it("says nothing about ordinary queries", () => {
    const fine = [
      "SELECT id, name FROM customers WHERE region = 'north' ORDER BY name",
      "SELECT c.id, c.name, o.amount FROM orders o JOIN customers c ON c.id = o.customer_id WHERE o.created_at >= now() - interval '7 days'",
      "INSERT INTO customers (id, name) VALUES (1, 'a')",
      "SELECT region, COUNT(*) FROM customers GROUP BY region HAVING COUNT(*) > 1",
      "SELECT * FROM customers c WHERE NOT EXISTS (SELECT 1 FROM blocked b WHERE b.customer_id = c.id)",
      "CREATE INDEX ON orders (customer_id)",
    ];
    for (const sql of fine) expect(rules(sql), sql).toEqual([]);
  });
});
