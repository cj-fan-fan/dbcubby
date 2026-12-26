import { describe, expect, it } from "vitest";

import {
  type ColumnPlan,
  columnSpecs,
  columnTags,
  datagenBlocked,
  datagenKind,
  defaultGen,
  formatRows,
  genChoices,
  genProblem,
  genSummary,
  initialColumns,
  keyPatternProblem,
  parseCount,
  parseSeed,
  prefsPlace,
  type Target,
  type TablePlan,
  totals,
} from "./datagen";

const target = (p: Partial<Target> = {}): Target => ({
  kind: "string",
  maxLen: null,
  intMin: null,
  intMax: null,
  precision: null,
  scale: null,
  time: "dateTime",
  boolAsInt: false,
  array: false,
  asciiOnly: false,
  ...p,
});

const col = (p: Partial<ColumnPlan> = {}): ColumnPlan => ({
  name: "c",
  typeText: "varchar(20)",
  nullable: false,
  target: target(),
  primaryKey: false,
  unique: false,
  references: null,
  auto: null,
  generated: false,
  default: null,
  values: [],
  check: null,
  suggested: { kind: "text", min: 5, max: 20 },
  suggestedNull: 0,
  ...p,
});

const kinds = (c: ColumnPlan) => genChoices(c).flatMap((g) => g.kinds);

describe("generator choices", () => {
  it("offers what fits the column", () => {
    const text = kinds(col());
    expect(text).toContain("email");
    expect(text).toContain("text");
    expect(text).not.toContain("foreign");
    expect(text).not.toContain("null");
    expect(text).not.toContain("default");

    const id = kinds(col({ target: target({ kind: "integer" }), auto: "自增", primaryKey: true }));
    expect(id.slice(0, 1)).toEqual(["skip"]);
    expect(id).toContain("sequence");
    expect(id).not.toContain("email");

    const fk = kinds(col({ references: "users(id)", nullable: true, target: target({ kind: "integer" }) }));
    expect(fk[0]).toBe("foreign");
    expect(fk).toContain("null");

    expect(kinds(col({ default: "now()", target: target({ kind: "dateTime" }) }))).toEqual(["default", "dateTime", "choice", "fixed"]);
    // A generated column can only be left to the database.
    expect(kinds(col({ generated: true }))).toEqual(["skip"]);
  });

  it("fits new generators to the column", () => {
    expect(defaultGen("int", col({ target: target({ kind: "integer", intMin: 0, intMax: 255 }) }))).toEqual({ kind: "int", min: 1, max: 255 });
    expect(defaultGen("int", col({ target: target({ kind: "integer", intMin: -128, intMax: 127 }) }))).toEqual({ kind: "int", min: -128, max: 127 });
    expect(defaultGen("text", col({ target: target({ maxLen: 3 }), suggested: { kind: "name" } }))).toEqual({ kind: "text", min: 3, max: 3 });
    expect(defaultGen("choice", col({ values: ["a", "b"] }))).toEqual({ kind: "choice", values: ["a", "b"] });
    expect(defaultGen("decimal", col({ target: target({ kind: "decimal", precision: 4, scale: 2 }) }))).toEqual({
      kind: "decimal",
      min: 0,
      max: 99,
      scale: null,
    });
    expect(defaultGen("dateTime", col({ target: target({ kind: "dateTime", time: "time" }) }))).toEqual({
      kind: "dateTime",
      min: "08:00:00",
      max: "20:00:00",
    });
    // The suggestion is kept when picked again.
    const c = col({ suggested: { kind: "int", min: 18, max: 60 }, target: target({ kind: "integer" }) });
    expect(defaultGen("int", c)).toEqual({ kind: "int", min: 18, max: 60 });
  });

  it("finds problems before asking the backend", () => {
    expect(genProblem({ kind: "int", min: 5, max: 1 }, col())).toBe("最小值大于最大值");
    expect(genProblem({ kind: "int", min: NaN, max: 1 }, col())).toBe("范围要填数字");
    expect(genProblem({ kind: "text", min: 30, max: 40 }, col({ target: target({ maxLen: 20 }) }))).toBe("列最长 20 个字符");
    expect(genProblem({ kind: "choice", values: [] }, col())).toBe("至少一个值");
    expect(genProblem({ kind: "null" }, col())).toBe("这一列不能为空");
    expect(genProblem({ kind: "null" }, col({ nullable: true }))).toBeNull();
    expect(genProblem({ kind: "email" }, col())).toBeNull();
  });

  it("describes generators and columns", () => {
    expect(genSummary({ kind: "int", min: 1, max: 9 })).toBe("整数 1 ~ 9");
    expect(genSummary({ kind: "sequence", step: 1 })).toBe("序号，从 现有最大值 + 1 开始，步长 1");
    expect(genSummary({ kind: "bool", ratio: 0.25 })).toBe("布尔，25% 为真");
    expect(columnTags(col({ primaryKey: true, auto: "自增" }))).toEqual(["主键", "自增"]);
    expect(columnTags(col({ unique: true, references: "u(id)" }))).toEqual(["唯一", "→ u(id)", "NOT NULL"]);
  });
});

describe("remembered settings", () => {
  const plan: TablePlan = {
    table: { database: "d", schema: null, name: "t" },
    rows: 0,
    references: [],
    columns: [
      col({ name: "email", suggested: { kind: "email" } }),
      col({ name: "age", nullable: true, target: target({ kind: "integer" }), suggested: { kind: "int", min: 1, max: 9 }, suggestedNull: 0.1 }),
      col({ name: "gone_type", suggested: { kind: "text", min: 1, max: 5 } }),
    ],
  };

  it("keeps saved choices that still fit", () => {
    const cols = initialColumns(plan, {
      rows: 50,
      columns: [
        { name: "email", gen: { kind: "username" }, nullRatio: 0 },
        { name: "age", gen: { kind: "int", min: 20, max: 30 }, nullRatio: 0.5 },
        // Saved when the column was a foreign key; no longer offered.
        { name: "gone_type", gen: { kind: "foreign" }, nullRatio: 0 },
        { name: "dropped", gen: { kind: "email" }, nullRatio: 0 },
      ],
    });
    expect(cols).toEqual([
      { name: "email", gen: { kind: "username" }, nullRatio: 0 },
      { name: "age", gen: { kind: "int", min: 20, max: 30 }, nullRatio: 0.5 },
      { name: "gone_type", gen: { kind: "text", min: 1, max: 5 }, nullRatio: 0 },
    ]);
    expect(initialColumns(plan, null).map((c) => c.gen.kind)).toEqual(["email", "int", "text"]);
  });

  it("remembers only changed columns, so untouched ones follow newer suggestions", () => {
    const cols = initialColumns(plan, null);
    cols[1] = { ...cols[1], gen: { kind: "int", min: 20, max: 30 } };
    const saved = columnSpecs(plan, cols);
    expect(saved.map((c) => c.name)).toEqual(["age"]);
    const better: TablePlan = {
      ...plan,
      columns: plan.columns.map((c) => (c.name === "email" ? { ...c, suggested: { kind: "username" } } : c)),
    };
    expect(initialColumns(better, { columns: saved }).map((c) => c.gen.kind)).toEqual(["username", "int", "text"]);
  });

  it("sends only what differs from the suggestion", () => {
    const cols = initialColumns(plan, null);
    expect(columnSpecs(plan, cols)).toEqual([]);
    cols[1] = { ...cols[1], nullRatio: 0 };
    cols[0] = { ...cols[0], gen: { kind: "fixed", value: "x" } };
    expect(columnSpecs(plan, cols)).toEqual([
      { name: "email", gen: { kind: "fixed", value: "x" }, nullRatio: 0 },
      { name: "age", gen: { kind: "int", min: 1, max: 9 }, nullRatio: 0 },
    ]);
  });

  it("keys settings by table", () => {
    expect(prefsPlace({ database: "d", schema: "s", name: "t" })).toBe("d\u001fs\u001ft");
    expect(prefsPlace({ database: "d", name: "t" })).toBe("d\u001f\u001ft");
  });
});

describe("fields and limits", () => {
  it("parses seeds and counts", () => {
    expect(parseSeed(" 42 ")).toBe(42);
    expect(parseSeed("")).toBeNull();
    expect(parseSeed("4x")).toBeNull();
    expect(parseSeed("99999999999999999")).toBeNull();
    expect(parseCount("1,000,000")).toBe(1_000_000);
    expect(parseCount("20000000")).toBe(10_000_000);
    expect(parseCount("abc")).toBeNull();
  });

  it("suggests per-batch commits for large runs", () => {
    expect(totals([500_000, 400_000])).toEqual({ total: 900_000, suggestBatch: false });
    expect(totals([500_000, 500_000]).suggestBatch).toBe(true);
    expect(formatRows(1_000_000)).toBe("100 万");
    expect(formatRows(1234)).toBe("1,234");
  });

  it("refuses production connections", () => {
    expect(datagenBlocked({ environment: "prod" })).toBe("生产连接不能生成测试数据");
    expect(datagenBlocked({ environment: "test" })).toBeNull();
    expect(datagenBlocked(undefined)).toBeNull();
  });

  it("knows which databases it fills", () => {
    expect(datagenKind("postgres")).toBe("sql");
    expect(datagenKind("mongodb")).toBe("mongo");
    expect(datagenKind("redis")).toBe("redis");
  });

  it("checks Redis key patterns", () => {
    expect(keyPatternProblem("user:{seq}", 10)).toBeNull();
    expect(keyPatternProblem("user", 1)).toBeNull();
    expect(keyPatternProblem("user", 2)).toMatch("{seq}");
    expect(keyPatternProblem(" ", 1)).toBe("填写 key 模式");
  });
});
