import { describe, expect, it } from "vitest";

import type { Dialect } from "./sql";
import { dangerOf, findDangers } from "./sqlDanger";
import { tokenizeSql } from "./sqlTokens";

const flagged = (sql: string, d: Dialect = "postgres") => dangerOf(sql, d) !== null;
const targets = (sql: string, d: Dialect = "postgres") =>
  dangerOf(sql, d)?.targets.map((t) => (t.schema ? `${t.schema}.${t.name}` : t.name));

describe("UPDATE / DELETE without WHERE", () => {
  it("flags the plain forms in every dialect", () => {
    for (const d of ["mysql", "postgres", "sqlite"] as Dialect[]) {
      expect(flagged("UPDATE orders SET status = 'x'", d)).toBe(true);
      expect(flagged("delete from orders", d)).toBe(true);
      expect(flagged("DELETE FROM orders;", d)).toBe(true);
      expect(flagged("UPDATE orders SET status = 'x' WHERE id = 1", d)).toBe(false);
      expect(flagged("DELETE FROM orders WHERE id = 1", d)).toBe(false);
    }
    expect(targets("UPDATE shop.orders o SET status = 1")).toEqual(["shop.orders"]);
    expect(targets('DELETE FROM "Order Items"')).toEqual(["Order Items"]);
  });

  it("MySQL multi-table forms", () => {
    expect(targets("UPDATE orders o JOIN customers c ON c.id = o.customer_id SET o.vip = 1", "mysql")).toEqual(["orders", "customers"]);
    expect(flagged("UPDATE orders o JOIN customers c ON c.id = o.customer_id SET o.vip = 1 WHERE c.level > 3", "mysql")).toBe(false);
    expect(targets("UPDATE a, b SET a.x = b.x", "mysql")).toEqual(["a", "b"]);
    expect(targets("DELETE o, i FROM orders o JOIN items i ON i.order_id = o.id", "mysql")).toEqual(["orders", "items"]);
    expect(flagged("DELETE o FROM orders o JOIN items i ON i.order_id = o.id WHERE i.qty = 0", "mysql")).toBe(false);
    expect(targets("DELETE FROM a, b USING a JOIN b ON a.id = b.id", "mysql")).toEqual(["a", "b"]);
    expect(flagged("DELETE FROM a, b USING a JOIN b ON a.id = b.id WHERE a.x = 1", "mysql")).toBe(false);
    expect(flagged("DELETE LOW_PRIORITY QUICK IGNORE FROM t", "mysql")).toBe(true);
  });

  it("PostgreSQL USING / FROM forms", () => {
    expect(targets("UPDATE orders SET total = s.total FROM sums s")).toEqual(["orders"]);
    expect(flagged("UPDATE orders SET total = s.total FROM sums s WHERE s.id = orders.id")).toBe(false);
    expect(targets("DELETE FROM ONLY orders USING customers c")).toEqual(["orders"]);
    expect(flagged("DELETE FROM orders USING customers c WHERE c.id = orders.customer_id")).toBe(false);
    expect(flagged("DELETE FROM orders RETURNING *")).toBe(true);
    expect(flagged("DELETE FROM orders WHERE CURRENT OF c")).toBe(false);
  });

  it("a LIMIT without WHERE touches some rows only", () => {
    expect(flagged("DELETE FROM logs LIMIT 1000", "mysql")).toBe(false);
    expect(flagged("UPDATE t SET a = 1 ORDER BY id LIMIT 5", "mysql")).toBe(false);
  });

  it("WHERE in strings, comments and subqueries is not the statement's", () => {
    expect(flagged("UPDATE t SET note = 'WHERE id = 1'")).toBe(true);
    expect(flagged("UPDATE t SET note = 1 -- WHERE id = 1")).toBe(true);
    expect(flagged("UPDATE t SET note = 1 /* WHERE id = 1 */")).toBe(true);
    expect(flagged("UPDATE t SET note = 1 # WHERE id = 1", "mysql")).toBe(true);
    expect(flagged('UPDATE t SET note = "WHERE id = 1"', "mysql")).toBe(true);
    expect(flagged("UPDATE t SET note = $$ WHERE id = 1 $$")).toBe(true);
    expect(flagged("UPDATE t SET note = E'it\\'s WHERE'")).toBe(true);
    expect(flagged("UPDATE t SET a = (SELECT max(x) FROM u WHERE u.id = 3)")).toBe(true);
    expect(flagged("UPDATE t SET a = (SELECT max(x) FROM u WHERE u.id = t.id)", "mysql")).toBe(true);
    expect(flagged("DELETE FROM t WHERE id IN (SELECT id FROM u)")).toBe(false);
    // `where` as a column name in quotes is not the keyword either.
    expect(flagged('UPDATE t SET "where" = 1')).toBe(true);
    expect(flagged("UPDATE t SET `where` = 1", "mysql")).toBe(true);
  });

  it("conditions that are always true", () => {
    for (const w of ["1=1", "1 = 1", "true", "TRUE", "1", "(1=1)", "'a' = 'a'", "2 > 1", "NOT false", "id = id", "t.id = t.id", "1=1 OR id = 5", "id = 5 OR 1=1", "1=1 AND 2=2", "name LIKE '%'", "0 = 0"]) {
      expect(flagged(`DELETE FROM t WHERE ${w}`), w).toBe(true);
    }
    expect(flagged("DELETE FROM t WHERE 1 || 0", "mysql")).toBe(true);
    for (const w of ["1=0", "false", "0", "id = 1", "1=1 AND id = 5", "id = id2", "a.id = b.id", "name LIKE 'a%'", "x = 'a' OR y = 'b'", "1 <> 1", "id IS NULL"]) {
      expect(flagged(`DELETE FROM t WHERE ${w}`), w).toBe(false);
    }
    expect(dangerOf("UPDATE t SET a = 1 WHERE 1=1", "mysql")?.reason).toContain("1=1");
  });
});

describe("TRUNCATE and DROP", () => {
  it("flags them with their objects", () => {
    expect(targets("TRUNCATE TABLE a, b CASCADE")).toEqual(["a", "b"]);
    expect(targets("truncate orders", "mysql")).toEqual(["orders"]);
    expect(targets("DROP TABLE IF EXISTS public.orders, items")).toEqual(["public.orders", "items"]);
    expect(dangerOf("DROP DATABASE shop", "mysql")?.targets).toEqual([{ type: "database", schema: null, name: "shop" }]);
    expect(dangerOf("DROP SCHEMA IF EXISTS sales CASCADE", "postgres")?.targets[0]).toMatchObject({ type: "schema", name: "sales" });
    expect(dangerOf("drop schema s", "mysql")?.kind).toBe("drop");
  });

  it("leaves other DDL and statements alone", () => {
    for (const s of [
      "DROP INDEX ix",
      "DROP VIEW v",
      "DROP TEMPORARY TABLE tmp",
      "CREATE TABLE t (id int)",
      "ALTER TABLE t ADD COLUMN x int",
      "SELECT * FROM t",
      "INSERT INTO t SELECT * FROM u",
      "SELECT 'DELETE FROM t'",
      "-- DELETE FROM t\nSELECT 1",
      "EXPLAIN DELETE FROM t",
      "EXPLAIN UPDATE t SET a = 1",
    ]) {
      expect(flagged(s, "mysql"), s).toBe(false);
      expect(flagged(s, "postgres"), s).toBe(false);
    }
  });
});

describe("CTEs and EXPLAIN ANALYZE", () => {
  it("looks into data-modifying CTEs and the main statement", () => {
    expect(flagged("WITH d AS (DELETE FROM t RETURNING *) SELECT count(*) FROM d")).toBe(true);
    expect(flagged("WITH d AS (DELETE FROM t WHERE x = 1 RETURNING *) SELECT count(*) FROM d")).toBe(false);
    expect(flagged("WITH s AS (SELECT id FROM u) DELETE FROM t")).toBe(true);
    expect(flagged("WITH s AS (SELECT id FROM u WHERE a = 1) DELETE FROM t WHERE id IN (SELECT id FROM s)")).toBe(false);
    expect(flagged("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5) UPDATE t SET a = 1", "mysql")).toBe(true);
  });

  it("EXPLAIN ANALYZE runs the statement", () => {
    expect(flagged("EXPLAIN ANALYZE DELETE FROM t")).toBe(true);
    expect(flagged("EXPLAIN (ANALYZE, BUFFERS) UPDATE t SET a = 1")).toBe(true);
    expect(flagged("EXPLAIN (COSTS OFF) UPDATE t SET a = 1")).toBe(false);
  });
});

describe("several statements", () => {
  it("lists every dangerous one with its index", () => {
    const found = findDangers(
      [{ sql: "SELECT 1" }, { sql: "DELETE FROM a" }, { sql: "UPDATE b SET x = 1 WHERE id = 2" }, { sql: "TRUNCATE c" }],
      "postgres",
    );
    expect(found.map((f) => [f.index, f.kind])).toEqual([
      [1, "delete"],
      [3, "truncate"],
    ]);
  });
});

describe("a lone \\r after a -- comment (agent approval window)", () => {
  // The agent's statement never goes through the editor, so a lone \r stays in it.
  const cases = {
    orTrue: "DELETE FROM t WHERE id = 1 -- c\rOR 1=1",
    orTrueLf: "DELETE FROM t WHERE id = 1 -- c\nOR 1=1",
    orTrueSpace: "UPDATE t SET x = 1 WHERE id = 1 -- c\r OR true",
    whereAfter: "DELETE FROM t -- c\rWHERE id = 1",
  };
  const why = (sql: string, d: Dialect) => dangerOf(sql, d)?.why ?? null;
  it("PostgreSQL ends the comment at \\r: what follows is code", () => {
    expect(why(cases.orTrue, "postgres")).toBe("alwaysTrue");
    expect(why(cases.orTrueLf, "postgres")).toBe("alwaysTrue");
    expect(why(cases.orTrueSpace, "postgres")).toBe("alwaysTrue");
    expect(why(cases.whereAfter, "postgres")).toBe(null);
    expect(findDangers([{ sql: cases.orTrue }], "postgres").map((d) => d.why)).toEqual(["alwaysTrue"]);
    expect(tokenizeSql("SELECT 1 -- c\rDROP TABLE t", "postgres").map((t) => t.up)).toEqual(["SELECT", "1", "DROP", "TABLE", "T"]);
    expect(tokenizeSql("SELECT '-- c\rx' -- y\rz", "postgres").map((t) => t.text)).toEqual(["SELECT", "'-- c\rx'", "z"]);
  });
  it("MySQL and SQLite keep the comment to \\n (as their servers do)", () => {
    for (const d of ["mysql", "sqlite"] as Dialect[]) {
      expect(why(cases.orTrue, d)).toBe(null);
      expect(why(cases.orTrueLf, d)).toBe("alwaysTrue");
      expect(why(cases.orTrueSpace, d)).toBe(null);
      expect(why(cases.whereAfter, d)).toBe("noWhere");
      expect(tokenizeSql("SELECT 1 -- c\rDROP TABLE t", d).map((t) => t.up)).toEqual(["SELECT", "1"]);
    }
  });
});

describe("the condition in the reason has no comments", () => {
  it("shows the condition the server reads, without `-- c` in the middle", () => {
    for (const [sql, d] of [
      ["DELETE FROM t WHERE id = 1 -- c\rOR 1=1", "postgres"],
      ["DELETE FROM t WHERE id = 1 -- c\nOR 1=1", "postgres"],
      ["DELETE FROM t WHERE id = 1 -- c\nOR 1=1", "mysql"],
      ["DELETE FROM t WHERE id = 1 /* c */ OR 1=1", "sqlite"],
    ] as [string, Dialect][]) {
      const got = dangerOf(sql, d);
      expect(got?.condition, `${d}: ${JSON.stringify(sql)}`).toBe("id = 1 OR 1=1");
      expect(got?.reason).not.toMatch(/--|\/\*/);
    }
    // Tokens written together stay together (`t.a`, `1=1`).
    expect(dangerOf("UPDATE t SET x = 1 WHERE t.a=1 OR 1=1", "postgres")?.condition).toBe("t.a=1 OR 1=1");
  });
});

describe("MariaDB statement heads", () => {
  it("SET STATEMENT … FOR: the statement after FOR is the one that runs", () => {
    expect(targets("SET STATEMENT max_statement_time=60 FOR DELETE FROM victim", "mysql")).toEqual(["victim"]);
    expect(dangerOf("SET STATEMENT max_statement_time=60 FOR TRUNCATE victim", "mysql")?.why).toBe("truncate");
    expect(dangerOf("set statement sql_mode='', foreign_key_checks=0 for drop table victim", "mysql")?.why).toBe("dropTable");
    expect(targets("SET STATEMENT a=1 FOR SET STATEMENT b=2 FOR UPDATE victim SET x = 1", "mysql")).toEqual(["victim"]);
    expect(targets("SET STATEMENT max_statement_time=(SELECT 1 FROM t FOR UPDATE) FOR DELETE FROM victim", "mysql")).toEqual(["victim"]);
    expect(flagged("SET STATEMENT max_statement_time=60 FOR DELETE FROM victim WHERE id = 1", "mysql")).toBe(false);
    expect(flagged("SET STATEMENT max_statement_time=60 FOR SELECT * FROM victim", "mysql")).toBe(false);
    expect(flagged("SET STATEMENT max_statement_time=60 FOR EXPLAIN DELETE FROM victim", "mysql")).toBe(false);
    expect(flagged("SET STATEMENT max_statement_time=60 FOR ANALYZE DELETE FROM victim", "mysql")).toBe(true);
    expect(flagged("SET sql_mode = ''", "mysql")).toBe(false);
    expect(flagged("SET @a = 1", "mysql")).toBe(false);
  });

  it("CREATE OR REPLACE TABLE / DATABASE / SCHEMA drops what was there", () => {
    expect(dangerOf("CREATE OR REPLACE TABLE victim (id int)", "mysql")).toMatchObject({ kind: "drop", why: "dropTable", targets: [{ type: "table", schema: null, name: "victim" }] });
    expect(targets("create or replace table shop.victim AS SELECT 1 AS id", "mysql")).toEqual(["shop.victim"]);
    expect(targets("CREATE OR REPLACE TABLE victim LIKE other", "mysql")).toEqual(["victim"]);
    expect(dangerOf("CREATE OR REPLACE DATABASE shop", "mysql")).toMatchObject({ why: "dropDatabase", targets: [{ type: "database", name: "shop" }] });
    expect(dangerOf("CREATE OR REPLACE SCHEMA shop", "mysql")?.kind).toBe("drop");
    for (const s of [
      "CREATE OR REPLACE TEMPORARY TABLE tmp (id int)",
      "CREATE OR REPLACE VIEW v AS SELECT 1",
      "CREATE OR REPLACE SEQUENCE s",
      "CREATE OR REPLACE INDEX ix ON t (a)",
      "CREATE OR REPLACE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.a = 1",
      "CREATE OR REPLACE FUNCTION f() RETURNS int RETURN 1",
      "CREATE OR REPLACE PROCEDURE p() SELECT 1",
      "CREATE OR REPLACE USER u",
      "CREATE TABLE t (id int)",
    ]) {
      expect(flagged(s, "mysql"), s).toBe(false);
    }
    // PostgreSQL has no CREATE OR REPLACE TABLE; its CREATE OR REPLACE VIEW stays alone.
    expect(flagged("CREATE OR REPLACE VIEW v AS SELECT 1", "postgres")).toBe(false);
  });

  it("ANALYZE [FORMAT=JSON] runs the statement", () => {
    expect(targets("ANALYZE DELETE FROM victim", "mysql")).toEqual(["victim"]);
    expect(targets("analyze format=json update victim set x = 1", "mysql")).toEqual(["victim"]);
    expect(flagged("ANALYZE DELETE FROM victim WHERE id = 1", "mysql")).toBe(false);
    expect(flagged("ANALYZE SELECT * FROM victim", "mysql")).toBe(false);
    expect(flagged("ANALYZE TABLE victim", "mysql")).toBe(false);
    expect(flagged("ANALYZE NO_WRITE_TO_BINLOG TABLE victim", "mysql")).toBe(false);
    expect(flagged("ANALYZE LOCAL TABLE victim", "mysql")).toBe(false);
    expect(flagged("ANALYZE victim", "postgres")).toBe(false);
    expect(flagged("ANALYZE VERBOSE victim", "postgres")).toBe(false);
  });
});
