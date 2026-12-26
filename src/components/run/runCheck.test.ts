import { beforeEach, describe, expect, it, vi } from "vitest";

// MongoDB / Redis dangerous operations are confirmed on every connection (1.2.0 restores the
// 1.0.0 behaviour); SQL keeps the 1.1.0 rule (production, or the "all connections" setting).
const asked: { tone?: string; title?: string; message?: string }[] = [];
let allSetting = false;
/** What the next questions are answered (default: go ahead). */
const answers: boolean[] = [];

vi.mock("@/components/ui/confirm", () => ({
  confirmAction: vi.fn(async (opts: { tone?: string }) => {
    asked.push(opts);
    return answers.shift() ?? true;
  }),
}));
vi.mock("@/lib/api", () => ({
  api: {
    settingsGet: async () => ({ settings: { confirmDangerousAll: allSetting, placeholders: false } }),
    tableRowEstimates: async () => [],
  },
}));
/** What the backend plans for the statements' backups. */
let plans: unknown[] | null = null;
vi.mock("@/lib/backup", async (original) => {
  const m = await original<typeof import("@/lib/backup")>();
  return { ...m, backupApi: { ...m.backupApi, plan: async () => plans } };
});
vi.mock("@/stores/paramAsk", () => ({ askParams: async () => ({}) }));

const { confirmDangerousCommand, prepareRun } = await import("./runCheck");
const { tr } = await import("@/i18n");

beforeEach(() => {
  asked.length = 0;
  answers.length = 0;
  allSetting = false;
});

describe("MongoDB / Redis dangerous operations", () => {
  it("are confirmed on a non-production connection with the setting off", async () => {
    await confirmDangerousCommand({ prod: false, message: "FLUSHDB", items: [{ text: "FLUSHDB", notes: [] }] });
    expect(asked).toHaveLength(1);
    expect(asked[0].tone).toBe("danger");
  });

  it("use the production look on production connections", async () => {
    await confirmDangerousCommand({ prod: true, message: "drop", items: [{ text: "db.c.drop()", notes: [] }] });
    expect(asked[0].tone).toBe("prod");
  });
});

describe("SQL dangerous statements", () => {
  const ctx = { connId: "c", database: "d", kind: "postgres" as const };
  const stmts = [{ sql: "DELETE FROM orders", from: 0, to: 18 }];

  it("are not asked about on a non-production connection by default", async () => {
    await prepareRun({ ...ctx, prod: false }, stmts as never);
    expect(asked).toHaveLength(0);
  });

  it("are asked about on production, or everywhere with the setting on", async () => {
    await prepareRun({ ...ctx, prod: true }, stmts as never);
    expect(asked).toHaveLength(1);
    allSetting = true;
    await prepareRun({ ...ctx, prod: false }, stmts as never);
    expect(asked).toHaveLength(2);
  });
});

describe("a typo in the first word (1.15.0)", () => {
  const ctx = { connId: "c", database: "d", kind: "postgres" as const };
  const typo = [{ sql: "SELEC * FROM r115_order", from: 0, to: 23 }];

  it("is asked about first, and cancelling runs nothing (no backup or other question follows)", async () => {
    answers.push(false);
    const out = await prepareRun({ ...ctx, prod: true }, typo as never);
    expect(out).toBeNull();
    expect(asked).toHaveLength(1);
    expect(asked[0].title).toBe(tr("run.typoTitle"));
    expect(asked[0].message).toContain("SELEC");
    expect(asked[0].message).toContain("不是 SQL 关键字，是不是打错了？");
  });

  it("仍然执行 goes on with every protection as before: the dangerous statement is still confirmed on production", async () => {
    const both = [...typo, { sql: "DELETE FROM orders", from: 25, to: 43 }];
    const out = await prepareRun({ ...ctx, prod: true }, both as never);
    expect(out).toEqual(both);
    expect(asked).toHaveLength(2);
    expect(asked[0].title).toBe(tr("run.typoTitle"));
    expect(asked[1].tone).toBe("prod");
  });

  it("a statement that starts right: no question", async () => {
    await prepareRun({ ...ctx, prod: false }, [{ sql: "  -- c\n(select 1)", from: 0, to: 18 }] as never);
    expect(asked).toHaveLength(0);
  });
});

describe("what the question says about undoing", () => {
  const ctx = { connId: "c", database: "d", kind: "postgres" as const, prod: true, session: async () => "s" };
  const stmts = [{ sql: "DELETE FROM orders", from: 0, to: 18 }];
  const plan = { enabled: true, mode: "tables", op: "delete", tables: [{ schema: null, name: "orders", structureOnly: false }], notes: [], why: null, totalBytes: 10, limitBytes: 100, tooBig: false, sizeUnknown: false, rowsAvailable: true, needsDecision: false };
  it("backed up first: not also 「无法撤销」; not backed up, or not known: still said", async () => {
    plans = [plan];
    await prepareRun(ctx, stmts as never);
    expect(asked[0].message).toBe(tr("run.statementBelowBackedUp"));
    expect(asked[0].message).not.toContain("无法撤销");
    for (const p of [[{ ...plan, enabled: false, mode: "none" }], [{ ...plan, mode: "unknown", needsDecision: true }], [plan, { ...plan, enabled: false }], null]) {
      plans = p;
      await prepareRun(ctx, stmts as never);
      expect(asked.at(-1)?.message).toBe(tr("run.statementBelowChangesWholeTable"));
    }
  });
});

// MariaDB: a dropped database's system-versioned tables and sequences aren't backed up. On a
// production connection the confirmation names them, without "backed up first"; elsewhere the
// backend asks when the statement runs, so nothing is asked here first.
describe("a dropped database with objects no backup holds", () => {
  const ctx = { connId: "c", database: "d", kind: "mysql" as const, session: async () => "s" };
  const stmts = [{ sql: "DROP DATABASE shop", from: 0, to: 18 }];
  const plan = { enabled: true, mode: "tables", op: "query", tables: [{ schema: null, name: "plain", structureOnly: false }], notes: [], why: null, totalBytes: 10, limitBytes: 100, tooBig: false, sizeUnknown: false, rowsAvailable: false, needsDecision: false };
  const lost = [{ what: "systemVersioned", names: ["shop.vt"] }];
  it("on production, named, without 「会先备份」 as the headline", async () => {
    plans = [{ ...plan, notBackedUp: lost }];
    await prepareRun({ ...ctx, prod: true }, stmts as never);
    const lines = (asked[0] as { backup?: { text: string }[] }).backup ?? [];
    expect(lines.map((l) => l.text)).toContain(tr("backup.lostOnDrop", { what: tr("backup.lostVersioned", { names: "shop.vt" }) }));
    expect(asked[0].message).not.toBe(tr("run.statementBelowBackedUp"));
  });
  it("off production: not asked here (the backend asks when it runs)", async () => {
    plans = [{ ...plan, notBackedUp: lost }];
    expect(await prepareRun({ ...ctx, prod: false }, stmts as never)).not.toBeNull();
    expect(asked).toHaveLength(0);
  });
});

// A dropped schema (PostgreSQL) or database (MySQL / MariaDB, also as DROP SCHEMA) that is backed
// up: the confirmation says what it holds besides its tables isn't in the backup, next to the
// lines it had (MariaDB's system-versioned tables and sequences too). Not for other statements,
// nor when the drop isn't backed up at all.
describe("a dropped schema or database, backed up", () => {
  const plan = { enabled: true, mode: "tables", op: "query", tables: [{ schema: null, name: "plain", structureOnly: false }], notes: [], why: null, totalBytes: 10, limitBytes: 100, tooBig: false, sizeUnknown: false, rowsAvailable: false, needsDecision: false };
  const lines = () => ((asked.at(-1) as { backup?: { text: string; lost?: boolean }[] }).backup ?? []);
  it("PostgreSQL DROP SCHEMA: functions, procedures, types and loose sequences", async () => {
    plans = [plan];
    await prepareRun({ connId: "c", database: "d", kind: "postgres", prod: true, session: async () => "s" }, [{ sql: "DROP SCHEMA app CASCADE", from: 0, to: 23 }] as never);
    expect(lines()).toContainEqual({ text: tr("backup.lostRoutinesSchema"), tone: "warn", lost: true });
    expect(asked.at(-1)?.message).not.toBe(tr("run.statementBelowBackedUp"));
  });
  it("MySQL / MariaDB DROP DATABASE or DROP SCHEMA: functions, procedures and events, with what MariaDB can't back up", async () => {
    const ctx = { connId: "c", database: "d", kind: "mysql" as const, prod: true, session: async () => "s" };
    for (const sql of ["DROP DATABASE shop", "DROP SCHEMA shop"]) {
      plans = [{ ...plan, notBackedUp: [{ what: "sequence", names: ["s1"] }] }];
      await prepareRun(ctx, [{ sql, from: 0, to: sql.length }] as never);
      const texts = lines().map((l) => l.text);
      expect(texts).toContain(tr("backup.lostRoutinesDatabase"));
      expect(texts).toContain(tr("backup.lostOnDrop", { what: tr("backup.lostSequences", { names: "s1" }) }));
    }
  });
  it("not for a table, nor a drop not backed up", async () => {
    const ctx = { connId: "c", database: "d", kind: "postgres" as const, prod: true, session: async () => "s" };
    plans = [plan];
    await prepareRun(ctx, [{ sql: "DROP TABLE orders", from: 0, to: 17 }] as never);
    expect(lines().map((l) => l.text)).not.toContain(tr("backup.lostRoutinesSchema"));
    for (const p of [{ ...plan, enabled: false }, { ...plan, mode: "none", tables: [] }, { ...plan, mode: "unknown", needsDecision: true, why: { why: "dropDatabase", name: "b" } }]) {
      plans = [p];
      await prepareRun(ctx, [{ sql: "DROP SCHEMA app", from: 0, to: 15 }] as never);
      expect(lines().map((l) => l.text)).not.toContain(tr("backup.lostRoutinesSchema"));
    }
  });
});
