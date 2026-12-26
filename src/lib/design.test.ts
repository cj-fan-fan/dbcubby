import { describe, expect, it } from "vitest";

import {
  type Column,
  type DesignPlan,
  ddlCount,
  features,
  guessFkColumn,
  isDesignable,
  moveColumn,
  movePkColumn,
  newColumn,
  newForeignKey,
  newIndex,
  newTable,
  planScript,
  rebaseDraft,
  removeColumn,
  reordersExisting,
  sameDesign,
  type TableDesign,
  togglePrimaryKey,
  typeCategory,
  typeText,
} from "./design";

function col(id: string, name: string, p: Partial<Column> = {}): Column {
  return { id, name, dataType: "int", nullable: true, ...p };
}

function table(): TableDesign {
  return {
    name: "orders",
    comment: null,
    columns: [col("c1", "id", { nullable: false }), col("c2", "customer_id"), col("c3", "email", { dataType: "varchar", length: "100" })],
    primaryKey: { name: null, columns: ["c1"] },
    indexes: [
      { id: "i1", name: "orders_customer_idx", parts: [{ column: "c2" }, { column: "c3", descending: true }] },
      { id: "i2", name: "orders_email_idx", parts: [{ column: "c3" }], include: ["c2"] },
      { id: "i3", name: "orders_lower_idx", parts: [{ column: null, expression: "lower(email)" }] },
    ],
    uniques: [{ id: "u1", name: "orders_email_key", columns: ["c3"] }],
    checks: [{ id: "k1", name: "orders_check", expression: "id > 0" }],
    foreignKeys: [{ id: "f1", name: "orders_customer_fk", columns: ["c2"], refTable: "customers", refColumns: ["id"] }],
    options: {},
  };
}

describe("designer edits", () => {
  it("removing a column removes what refers to it", () => {
    const t = removeColumn(table(), "c3");
    expect(t.columns.map((c) => c.name)).toEqual(["id", "customer_id"]);
    // The two-part index keeps its other part; the single-part one goes; expressions stay.
    expect(t.indexes.map((i) => i.name)).toEqual(["orders_customer_idx", "orders_lower_idx"]);
    expect(t.indexes[0].parts).toEqual([{ column: "c2" }]);
    expect(t.uniques).toEqual([]);
    expect(t.foreignKeys).toHaveLength(1);

    const u = removeColumn(table(), "c2");
    expect(u.foreignKeys).toEqual([]);
    expect(u.indexes.find((i) => i.id === "i2")?.include).toEqual([]);
    expect(removeColumn(table(), "c1").primaryKey).toBeNull();
  });

  it("primary key: toggling makes the column NOT NULL and keeps the key order", () => {
    let t = togglePrimaryKey(table(), "c2");
    expect(t.primaryKey?.columns).toEqual(["c1", "c2"]);
    expect(t.columns[1].nullable).toBe(false);
    t = movePkColumn(t, "c2", -1);
    expect(t.primaryKey?.columns).toEqual(["c2", "c1"]);
    expect(movePkColumn(t, "c2", -1)).toBe(t);
    t = togglePrimaryKey(togglePrimaryKey(t, "c1"), "c2");
    expect(t.primaryKey).toBeNull();
  });

  it("moving columns and telling whether existing ones were reordered", () => {
    const original = table();
    const added = { ...original, columns: [...original.columns, col("new:x", "note")] };
    expect(reordersExisting(original, moveColumn(added, "c1", 1))).toBe(true);
    // Only the order among existing columns counts.
    expect(reordersExisting(original, moveColumn(added, "new:x", -1))).toBe(false);
    expect(reordersExisting(original, added)).toBe(false);
    // A new column moved between new columns does not reorder existing ones.
    const two = { ...added, columns: [...added.columns, col("new:y", "note2")] };
    expect(reordersExisting(original, moveColumn(two, "new:y", -1))).toBe(false);
    expect(reordersExisting(original, removeColumn(original, "c2"))).toBe(false);
    expect(reordersExisting(null, added)).toBe(false);
    expect(moveColumn(original, "c1", -1)).toBe(original);
  });

  it("compares designs ignoring unset fields, but not an empty default", () => {
    const a = table();
    const b: TableDesign = JSON.parse(JSON.stringify(a));
    b.columns[1] = { ...b.columns[1], comment: "", length: null, values: [], unsigned: false };
    b.indexes[0] = { ...b.indexes[0], concurrently: true };
    expect(sameDesign(a, b)).toBe(true);
    b.columns[1] = { ...b.columns[1], default: { kind: "value", text: "" } };
    expect(sameDesign(a, b)).toBe(false);
    const c: TableDesign = JSON.parse(JSON.stringify(b));
    c.columns[1].default = { kind: "expression", text: "" };
    expect(sameDesign(b, c)).toBe(false);
    expect(sameDesign(a, moveColumn(a, "c2", 1))).toBe(false);
  });

  it("new items get free names and fresh ids", () => {
    const t = table();
    const c = newColumn("mysql", { ...t, columns: [...t.columns, col("c9", "column")] });
    expect(c.name).toBe("column2");
    expect(c.length).toBe("255");
    expect(c.id.startsWith("new:")).toBe(true);
    expect(newIndex(t, "c3")).toMatchObject({ name: "orders_email_idx2", parts: [{ column: "c3" }] });
    expect(newForeignKey(t).name).toBe("orders_fk");
    const pg = newTable("postgres", "t");
    expect(pg.columns[0]).toMatchObject({ name: "id", auto: "identityByDefault", nullable: false });
    expect(pg.primaryKey?.columns).toEqual([pg.columns[0].id]);
    expect(newTable("mysql", "t", null).options.engine).toBe("InnoDB");
  });
});

describe("foreign key pairs", () => {
  it("guesses the local column from the referenced table name", () => {
    const cols = [col("c1", "id"), col("c2", "owner_id"), col("c3", "customer_id"), col("c4", "categoryId"), col("c5", "note")];
    expect(guessFkColumn(cols, "design_walk_customers", [])?.id).toBe("c3");
    expect(guessFkColumn(cols, "categories", [])?.id).toBe("c4");
    expect(guessFkColumn(cols, "customers", ["c3"])?.id).toBe("c2");
    expect(guessFkColumn(cols, "things", [])?.id).toBe("c2");
    expect(guessFkColumn([col("c1", "id"), col("c5", "note")], "things", ["c1"])?.id).toBe("c5");
    expect(guessFkColumn([col("c1", "id")], "things", ["c1"])).toBeUndefined();
  });
});

describe("dialects", () => {
  it("knows which connections have a designer", () => {
    expect(["mysql", "postgres", "sqlite", "mongodb", "redis"].map((k) => isDesignable(k as never))).toEqual([
      true,
      true,
      true,
      false,
      false,
    ]);
  });

  it("features follow the dialect and version", () => {
    expect(features("postgres", "PostgreSQL 17.12").virtualGenerated).toBe(false);
    expect(features("postgres", "PostgreSQL 18.1").virtualGenerated).toBe(true);
    expect(features("postgres").reorder).toBe(false);
    expect(features("mysql").prefix).toBe(true);
    expect(features("sqlite").columnComments).toBe(false);
  });

  it("type text and categories", () => {
    expect(typeText("mysql", col("a", "a", { dataType: "decimal", length: "10", scale: "2", unsigned: true }))).toBe("decimal(10,2) unsigned");
    expect(typeText("mysql", col("a", "a", { dataType: "enum", values: ["a", "it's"] }))).toBe("enum('a','it''s')");
    expect(typeText("postgres", col("a", "a", { dataType: "text", array: true }))).toBe("text[]");
    expect(typeCategory("sqlite", [], "VARCHAR(10)")).toBe("string");
    expect(typeCategory("sqlite", [], "BIGINT")).toBe("integer");
    expect(typeCategory("postgres", [{ name: "mood", category: "enum", length: false, scale: false, defaultLength: null, values: ["ok"] }], "mood")).toBe("enum");
    expect(typeCategory("mysql", [], "datetime")).toBe("datetime");
  });

  it("plan helpers leave out comments and bookkeeping", () => {
    const plan = {
      statements: [
        { sql: "BEGIN", role: "begin" },
        { sql: "-- 整张表会重建", role: "ddl" },
        { sql: "ALTER TABLE t ADD COLUMN a int", role: "ddl" },
        { sql: "CREATE INDEX CONCURRENTLY i ON t (a)", role: "afterCommit" },
        { sql: "COMMIT", role: "commit" },
      ],
    } as unknown as DesignPlan;
    expect(ddlCount(plan)).toBe(3);
    expect(planScript(plan)).toBe("BEGIN;\nALTER TABLE t ADD COLUMN a int;\nCREATE INDEX CONCURRENTLY i ON t (a);\nCOMMIT;");
  });
});

describe("after a save that stopped halfway", () => {
  // MySQL ran: rename email → mail, add age; then failed: name's longer type, the index on
  // age, dropping note and the new foreign key did not run. Column ids are positions, read again.
  const before: TableDesign = {
    name: "users",
    comment: null,
    columns: [
      col("c1", "id", { nullable: false }),
      col("c2", "email", { dataType: "varchar", length: "100" }),
      col("c3", "name", { dataType: "varchar", length: "50" }),
      col("c4", "note", { dataType: "text" }),
    ],
    primaryKey: { name: "PRIMARY", columns: ["c1"] },
    indexes: [{ id: "i1", name: "users_email_idx", parts: [{ column: "c2" }] }],
    uniques: [],
    checks: [],
    foreignKeys: [],
    options: { engine: "InnoDB" },
  };
  const draft: TableDesign = {
    ...before,
    comment: "people",
    columns: [
      col("c1", "id", { nullable: false }),
      col("c2", "mail", { dataType: "varchar", length: "100" }),
      col("c3", "name", { dataType: "varchar", length: "200" }),
      col("new:a", "age", { dataType: "int", unsigned: true }),
      col("new:b", "team_id", { dataType: "bigint" }),
    ],
    indexes: [
      { id: "i1", name: "users_email_idx", parts: [{ column: "c2" }] },
      { id: "new:i", name: "users_age_idx", parts: [{ column: "new:a" }] },
    ],
    foreignKeys: [{ id: "new:f", name: "", columns: ["new:b"], refTable: "teams", refColumns: ["id"] }],
  };
  const now: TableDesign = {
    ...before,
    columns: [
      col("c1", "id", { nullable: false }),
      col("c2", "mail", { dataType: "varchar", length: "100" }),
      col("c3", "name", { dataType: "varchar", length: "50" }),
      col("c4", "note", { dataType: "text" }),
      // Added; the server spells the type its own way.
      col("c5", "age", { dataType: "int", unsigned: true, comment: "" }),
      col("c6", "team_id", { dataType: "bigint" }),
    ],
    indexes: [{ id: "i1", name: "users_email_idx", parts: [{ column: "c2" }] }],
  };

  it("keeps what did not run, and only that", () => {
    const r = rebaseDraft(before, draft, now);
    expect(r.columns.map((c) => [c.id, c.name])).toEqual([
      ["c1", "id"],
      ["c2", "mail"],
      ["c3", "name"],
      ["c5", "age"],
      ["c6", "team_id"],
    ]);
    // Still to do: the longer type, the dropped column (gone from the draft), the index, the
    // foreign key (on the column added meanwhile) and the comment.
    expect(r.columns.find((c) => c.name === "name")!.length).toBe("200");
    expect(r.columns.some((c) => c.name === "note")).toBe(false);
    expect(r.indexes.map((i) => [i.name, i.parts[0].column])).toEqual([
      ["users_email_idx", "c2"],
      ["users_age_idx", "c5"],
    ]);
    expect(r.foreignKeys).toEqual([{ id: "new:f", name: "", columns: ["c6"], refTable: "teams", refColumns: ["id"] }]);
    expect(r.comment).toBe("people");
    expect(r.primaryKey).toEqual({ name: "PRIMARY", columns: ["c1"] });
    // Done changes come from the table: no difference left for them.
    expect(r.columns.find((c) => c.name === "age")).toEqual(now.columns[4]);
  });

  it("is the table itself when everything ran", () => {
    const done: TableDesign = {
      ...now,
      comment: "people",
      columns: now.columns.filter((c) => c.name !== "note").map((c) => (c.name === "name" ? { ...c, length: "200" } : c)),
      indexes: [...now.indexes, { id: "i2", name: "users_age_idx", parts: [{ column: "c5" }] }],
      foreignKeys: [{ id: "f1", name: "users_ibfk_1", columns: ["c6"], refTable: "teams", refColumns: ["id"] }],
    };
    expect(sameDesign(rebaseDraft(before, draft, done), done)).toBe(true);
  });

  it("never drops what the user did not see", () => {
    const meanwhile: TableDesign = {
      ...now,
      columns: [...now.columns, col("c7", "added_elsewhere")],
      checks: [{ id: "k1", name: "other_check", expression: "id > 0" }],
    };
    const r = rebaseDraft(before, draft, meanwhile);
    expect(r.columns.some((c) => c.name === "added_elsewhere")).toBe(true);
    expect(r.checks.map((c) => c.name)).toEqual(["other_check"]);
  });

  it("keeps a rename that did not run on the column as it is", () => {
    const notRenamed: TableDesign = { ...now, columns: now.columns.map((c) => (c.id === "c2" ? { ...c, name: "email" } : c)) };
    const r = rebaseDraft(before, draft, notRenamed);
    const mail = r.columns.find((c) => c.id === "c2")!;
    expect(mail.name).toBe("mail");
    expect(r.indexes[0].parts[0].column).toBe("c2");
  });
});
