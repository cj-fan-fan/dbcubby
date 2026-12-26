import { describe, expect, it } from "vitest";

import type { Dialect } from "./sql";
import { bindStatement, checkParam, findPlaceholders, placeholderNames } from "./sqlParams";

const names = (sql: string, d: Dialect) => findPlaceholders(sql, d).map((p) => p.name);

describe("finding placeholders", () => {
  it("MySQL and SQLite: :name and ?", () => {
    for (const d of ["mysql", "sqlite"] as Dialect[]) {
      expect(names("SELECT * FROM t WHERE id = :id AND name = ? AND x = ?", d)).toEqual([":id", "?1", "?2"]);
      expect(names("SELECT * FROM t WHERE a = :a OR b = :a", d)).toEqual([":a", ":a"]);
    }
    expect(names("SELECT ?3", "sqlite")).toEqual(["?3"]);
  });

  it("PostgreSQL: :name and $1, never ?", () => {
    expect(names("SELECT * FROM t WHERE id = $1 AND name = :name", "postgres")).toEqual(["$1", ":name"]);
    expect(names("SELECT data ? 'key', data ?| array['a'], data ?& array['b'] FROM t", "postgres")).toEqual([]);
  });

  it("not in strings, comments or quoted identifiers", () => {
    expect(names("SELECT ':x', '?', \"?\" FROM t -- :y ?\n/* :z ? */ WHERE a = 1", "sqlite")).toEqual([]);
    expect(names("SELECT ':x' FROM t # :y ?", "mysql")).toEqual([]);
    expect(names('SELECT "a ? :b" FROM t', "mysql")).toEqual([]);
    expect(names("SELECT `a?` FROM t", "mysql")).toEqual([]);
    expect(names("SELECT E'it\\'s :x', '$1' FROM t", "postgres")).toEqual([]);
    expect(names("SELECT '12:30:00'::time", "postgres")).toEqual([]);
  });

  it("PostgreSQL casts, $$ bodies and slices", () => {
    expect(names("SELECT a::text, b::int[] FROM t WHERE c = :c", "postgres")).toEqual([":c"]);
    expect(names("SELECT $$ :x $1 $$, $tag$ ? $tag$", "postgres")).toEqual([]);
    expect(names("SELECT arr[1:n], arr[:2] FROM t", "postgres")).toEqual([]);
    expect(names("SELECT x::numeric(10, 2) FROM t WHERE y = $2", "postgres")).toEqual(["$2"]);
  });

  it("MySQL := and @variables", () => {
    expect(names("SET @x := 5", "mysql")).toEqual([]);
    expect(names("SELECT @rank := @rank + 1, @@sql_mode FROM t", "mysql")).toEqual([]);
    expect(names("SELECT @a, :b FROM t", "mysql")).toEqual([":b"]);
  });

  it("statements that own their parameters", () => {
    expect(names("PREPARE p (int) AS SELECT $1", "postgres")).toEqual([]);
    expect(names("CREATE FUNCTION f(int) RETURNS int LANGUAGE sql RETURN $1 + 1", "postgres")).toEqual([]);
    expect(names("CREATE OR REPLACE FUNCTION f(a int) RETURNS int AS $$ SELECT $1 $$ LANGUAGE sql", "postgres")).toEqual([]);
    expect(names("PREPARE s FROM 'SELECT ?'", "mysql")).toEqual([]);
  });

  it("numbers ? across a run of statements", () => {
    const n = { n: 0 };
    expect(findPlaceholders("SELECT ?", "mysql", n).map((p) => p.name)).toEqual(["?1"]);
    expect(findPlaceholders("SELECT ?, ?", "mysql", n).map((p) => p.name)).toEqual(["?2", "?3"]);
  });

  it("lists each name once", () => {
    expect(placeholderNames(findPlaceholders("SELECT :a, :b, :a, $1", "postgres"))).toEqual([":a", ":b", "$1"]);
  });
});

describe("binding", () => {
  const v = (value: string, type: "text" | "number" = "text") => ({ type, value });

  it("PostgreSQL: $n stays, names get the next numbers, one value per number", () => {
    const sql = "SELECT * FROM t WHERE a = :a AND b = $1 AND c = :a AND d = :d";
    const b = bindStatement(sql, "postgres", findPlaceholders(sql, "postgres"), { ":a": v("x"), $1: v("1", "number"), ":d": v("y") });
    expect(b.sql).toBe("SELECT * FROM t WHERE a = $2 AND b = $1 AND c = $2 AND d = $3");
    expect(b.params.map((p) => [p.name, p.value])).toEqual([
      ["$1", "1"],
      [":a", "x"],
      [":d", "y"],
    ]);
  });

  it("MySQL / SQLite: ? per occurrence, repeated names repeat their value", () => {
    const sql = "SELECT * FROM t WHERE a = :a AND b = ? AND c = :a";
    const b = bindStatement(sql, "mysql", findPlaceholders(sql, "mysql"), { ":a": v("x"), "?1": v("2", "number") });
    expect(b.sql).toBe("SELECT * FROM t WHERE a = ? AND b = ? AND c = ?");
    expect(b.params.map((p) => p.value)).toEqual(["x", "2", "x"]);
  });

  it("never puts a value into the SQL text", () => {
    const sql = "SELECT * FROM t WHERE name = :name";
    const b = bindStatement(sql, "sqlite", findPlaceholders(sql, "sqlite"), { ":name": v("x' OR '1'='1") });
    expect(b.sql).toBe("SELECT * FROM t WHERE name = ?");
    expect(b.params[0].value).toBe("x' OR '1'='1");
  });
});

describe("values", () => {
  it("checks values by type", () => {
    expect(checkParam({ type: "number", value: "12.5" })).toBeNull();
    expect(checkParam({ type: "number", value: "-1e3" })).toBeNull();
    expect(checkParam({ type: "number", value: "12a" })).not.toBeNull();
    expect(checkParam({ type: "bool", value: "true" })).toBeNull();
    expect(checkParam({ type: "bool", value: "yes" })).not.toBeNull();
    expect(checkParam({ type: "datetime", value: "2026-12-11 10:30:00" })).toBeNull();
    expect(checkParam({ type: "datetime", value: "2026-12-11" })).toBeNull();
    expect(checkParam({ type: "datetime", value: "2026-12-11T10:30:00.123+08:00" })).toBeNull();
    expect(checkParam({ type: "datetime", value: "yesterday" })).not.toBeNull();
    expect(checkParam({ type: "text", value: "anything" })).toBeNull();
    expect(checkParam({ type: "null", value: "" })).toBeNull();
  });
});
