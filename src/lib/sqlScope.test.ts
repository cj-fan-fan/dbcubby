import { describe, expect, it } from "vitest";

import { scopeCompletion } from "./sqlScope";

const TABLES: Record<string, string[]> = {
  x: ["a", "b", "c"],
  users: ["id", "name", "email"],
  orders: ["id", "user_id", "total"],
  "app.items": ["sku", "price"],
};
const tables = (parts: string[]) => TABLES[parts.join(".").toLowerCase()] ?? null;

/** Completion at `|` in `sql`. */
function at(sql: string, dialect: "postgres" | "mysql" | "sqlite" = "postgres") {
  const cursor = sql.indexOf("|");
  return scopeCompletion(sql.replace("|", ""), cursor, dialect, tables);
}
const cols = (sql: string, dialect?: "postgres" | "mysql" | "sqlite") => at(sql, dialect)?.columns ?? null;

describe("scopeCompletion", () => {
  it("CTE columns, explicit lists win, partial words", () => {
    expect(cols("WITH t AS (SELECT a, b FROM x) SELECT t.| FROM t")).toEqual(["a", "b"]);
    expect(at("WITH t AS (SELECT a, b FROM x) SELECT t.| FROM t")?.source).toBe("cte");
    expect(cols("WITH t(p, q) AS (SELECT a, b FROM x) SELECT t.| FROM t")).toEqual(["p", "q"]);
    const r = at("WITH t AS (SELECT a, b FROM x) SELECT t.a| FROM t");
    expect(r?.columns).toEqual(["a", "b"]);
    expect(r?.from).toBe("WITH t AS (SELECT a, b FROM x) SELECT t.".length);
    // Before the FROM is written, and through an alias of the CTE.
    expect(cols("WITH t AS (SELECT a, b FROM x) SELECT t.|")).toEqual(["a", "b"]);
    expect(cols("WITH t AS (SELECT a, b FROM x) SELECT z.| FROM t z")).toEqual(["a", "b"]);
    // Several CTEs; one built on another; MATERIALIZED.
    expect(
      cols("WITH u AS (SELECT id AS uid, name FROM users), v AS MATERIALIZED (SELECT uid, 1 AS one FROM u) SELECT v.| FROM v"),
    ).toEqual(["uid", "one"]);
  });

  it("select list names: aliases, qualified columns, stars; unnamed expressions skipped", () => {
    expect(cols("WITH t AS (SELECT x.a, b AS bee, count(*) n, a + b, 'k' AS k, CASE WHEN a THEN 1 END FROM x) SELECT t.| FROM t")).toEqual([
      "a",
      "bee",
      "n",
      "k",
    ]);
    expect(cols("WITH t AS (SELECT * FROM x) SELECT t.| FROM t")).toEqual(["a", "b", "c"]);
    expect(cols("WITH t AS (SELECT u.*, o.total FROM users u JOIN orders o ON o.user_id = u.id) SELECT t.| FROM t")).toEqual([
      "id",
      "name",
      "email",
      "total",
    ]);
    expect(cols("WITH t AS (SELECT DISTINCT ON (a) a, b FROM x) SELECT t.| FROM t")).toEqual(["a", "b"]);
    expect(cols("WITH t AS (SELECT * FROM app.items) SELECT t.| FROM t")).toEqual(["sku", "price"]);
  });

  it("recursive CTE: the first SELECT's columns", () => {
    const sql =
      "WITH RECURSIVE tree AS (SELECT id, name, 0 AS depth FROM users UNION ALL " +
      "SELECT u.id, u.name, tree.depth + 1 FROM users u JOIN tree ON tree.id = u.id) SELECT tree.| FROM tree";
    expect(cols(sql)).toEqual(["id", "name", "depth"]);
    // Inside its own recursive part.
    expect(
      cols("WITH RECURSIVE tree AS (SELECT id, 0 AS depth FROM users UNION ALL SELECT tree.| FROM users u JOIN tree ON 1=1) SELECT 1"),
    ).toEqual(["id", "depth"]);
    // A self-referencing star does not loop.
    expect(cols("WITH RECURSIVE r AS (SELECT * FROM r) SELECT r.| FROM r")).toBeNull();
  });

  it("subquery aliases, column alias lists, nesting at any depth", () => {
    expect(cols("SELECT s.| FROM (SELECT id, name FROM users) s")).toEqual(["id", "name"]);
    expect(at("SELECT s.| FROM (SELECT id, name FROM users) s")?.source).toBe("subquery");
    expect(cols("SELECT s.| FROM (SELECT id, name FROM users) AS s(k, v)")).toEqual(["k", "v"]);
    expect(cols("SELECT s.| FROM (SELECT * FROM (SELECT * FROM (SELECT a, c FROM x) i1) i2) s")).toEqual(["a", "c"]);
    // In a subquery of a subquery, an alias of an enclosing query (correlation).
    expect(
      cols("SELECT * FROM (SELECT id FROM users) o WHERE EXISTS (SELECT 1 FROM (SELECT * FROM orders) z WHERE z.user_id = o.|)"),
    ).toEqual(["id"]);
    // The innermost definition wins.
    expect(cols("SELECT * FROM (SELECT a FROM x) s WHERE 1 IN (SELECT s.| FROM (SELECT b FROM x) s)")).toEqual(["b"]);
    // CTE inside a subquery, used further in.
    expect(cols("SELECT * FROM (WITH w AS (SELECT name FROM users) SELECT * FROM (SELECT w.| FROM w) q) s")).toEqual(["name"]);
    // Joins, parenthesised joins, LATERAL.
    expect(cols("SELECT s.| FROM users u JOIN LATERAL (SELECT total FROM orders) s ON true")).toEqual(["total"]);
    expect(cols("SELECT s.| FROM ((users u JOIN (SELECT a FROM x) s ON true))")).toEqual(["a"]);
    // A union in a derived table: the first SELECT's columns.
    expect(cols("SELECT s.| FROM (SELECT a FROM x UNION SELECT b FROM x) s")).toEqual(["a"]);
  });

  it("real tables behind aliases in nested queries", () => {
    expect(cols("SELECT * FROM users WHERE id IN (SELECT o.| FROM orders o)")).toEqual(["id", "user_id", "total"]);
    expect(at("SELECT * FROM users WHERE id IN (SELECT o.| FROM orders o)")?.source).toBe("table");
    expect(cols("WITH t AS (SELECT 1) SELECT q.| FROM unknown_table q")).toBeNull();
  });

  it("only after a qualifier; strings and comments do not count", () => {
    expect(cols("WITH t AS (SELECT a FROM x) SELECT | FROM t")).toBeNull();
    expect(cols("WITH t AS (SELECT a FROM x) SELECT 't.|' FROM t")).toBeNull();
    expect(cols("WITH t AS (SELECT a /* , zzz */ FROM x) SELECT t.| FROM t")).toEqual(["a"]);
    expect(cols("WITH t AS (SELECT a FROM x) SELECT 1 FROM t -- t.|")).toBeNull();
    // `schema.table.`: not a CTE.
    expect(cols("WITH t AS (SELECT a FROM x) SELECT app.t.| FROM t")).toBeNull();
    // Unknown qualifier.
    expect(cols("WITH t AS (SELECT a FROM x) SELECT nope.| FROM t")).toBeNull();
  });

  it("dialect quoting and MySQL forms", () => {
    expect(cols("WITH `t` AS (SELECT `a`, b FROM x) SELECT `t`.| FROM `t`", "mysql")).toEqual(["a", "b"]);
    expect(cols('WITH "T" AS (SELECT "Mixed" FROM x) SELECT "T".| FROM "T"')).toEqual(["Mixed"]);
    expect(cols("SELECT s.| FROM (SELECT SQL_NO_CACHE a FROM x) s", "mysql")).toEqual(["a"]);
    expect(cols("SELECT s.| FROM [x] JOIN (SELECT [a] FROM x) s", "sqlite")).toEqual(["a"]);
  });

  it("stays fast on a 2000-line file", () => {
    const body = Array.from(
      { length: 2000 },
      (_, i) => `  c${i} AS (SELECT a AS a${i}, b, (SELECT max(c) FROM x WHERE x.a = ${i}) AS m${i} FROM x WHERE b > ${i}),`,
    ).join("\n");
    const sql = `WITH base AS (SELECT * FROM users),\n${body}\n  last AS (SELECT * FROM c1999)\nSELECT last.| FROM last JOIN base ON true`;
    expect(sql.split("\n").length).toBeGreaterThan(2000);
    cols(sql); // warm up the JIT
    const t0 = performance.now();
    const runs = 10;
    let r: string[] | null = null;
    for (let i = 0; i < runs; i++) r = cols(sql);
    const ms = (performance.now() - t0) / runs;
    console.log(`CTE completion, one ${sql.split("\n").length}-line statement (${sql.length} chars): ${ms.toFixed(2)} ms`);
    expect(r).toEqual(["a1999", "b", "m1999"]);
    expect(ms).toBeLessThan(50);
  });
});
