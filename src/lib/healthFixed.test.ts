import { describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { RUN } from "@/lib/__fixtures__/health";
import file from "@/lib/__fixtures__/r113_file.json";
import { compare, type HealthFile, lookedAgain, pickBase, type Run } from "@/lib/health";

// 1.13.0: a target this run couldn't look at is never "fixed".
describe("fixed only where this run looked again", () => {
  it("a saved file: a locked table that couldn't be sampled is not fixed (written before `unseen` existed)", () => {
    const f = file as unknown as HealthFile;
    const c = compare(f.last as Run, f.previous, f);
    const fixed = c.fixed.map((x) => `${x.check}:${x.target.table}`);
    expect(fixed).not.toContain("plaintext_password:r113_lk");
  });

  const pw = (table: string) => ({ check: "plaintext_password", level: "danger" as const, target: { schema: "public", table, column: "password" } });
  const run = (findings: ReturnType<typeof pw>[], checks: Run["checks"], extra: Partial<Run> = {}): Run => ({ ...RUN, findings, checks, complete: true, ...extra });
  const before = run([pw("a"), pw("b")], [{ check: "plaintext_password", status: "findings", checked: 2, total: 2 }], { at: 1 });

  it("with a list of unseen places: the unseen table isn't fixed, a table looked at again is", () => {
    const now = run([], [{ check: "plaintext_password", status: "ok", checked: 1, total: 2, notes: ["partial"], unseen: [{ schema: "public", table: "a" }] }], { at: 2 });
    expect(compare(now, before, null).fixed.map((x) => x.target.table)).toEqual(["b"]);
  });

  it("an unseen column only covers that column", () => {
    const now = run([], [{ check: "plaintext_password", status: "ok", checked: 1, total: 2, notes: ["partial"], unseen: [{ schema: "public", table: "a", column: "password" }, { schema: "public", table: "b", column: "other" }] }], { at: 2 });
    expect(compare(now, before, null).fixed.map((x) => x.target.table)).toEqual(["b"]);
  });

  it("partial without a list, short of the total, capped, over the unseen limit, or cut at the finding limit: nothing is fixed", () => {
    const cases: Run["checks"][number][] = [
      { check: "plaintext_password", status: "ok", notes: ["partial"] },
      { check: "plaintext_password", status: "ok", checked: 1, total: 2 },
      { check: "plaintext_password", status: "ok", checked: 2, total: 2, notes: ["capped"] },
      { check: "plaintext_password", status: "ok", notes: ["partial", "unseenMore"], unseen: [{ table: "zzz" }] },
      { check: "plaintext_password", status: "findings", more: 1 },
      { check: "plaintext_password", status: "notChecked", reason: "no_permission" },
    ];
    for (const c of cases) expect(compare(run([], [c], { at: 2 }), before, null).fixed, JSON.stringify(c)).toEqual([]);
  });

  it("all looked at again: both fixed", () => {
    const now = run([], [{ check: "plaintext_password", status: "ok", checked: 2, total: 2 }], { at: 2 });
    expect(lookedAgain(now, pw("a"))).toBe(true);
    expect(compare(now, before, null).fixed.length).toBe(2);
  });
});

// 1.13.0: after switching database in the tab, never compare with another database.
describe("the base is the same database", () => {
  const r = (at: number, database: string | null, complete = true): Run => ({ ...RUN, at, database, complete, checks: [], findings: [] });

  it("picks the latest complete earlier run of the same database", () => {
    const prev = r(1, "app");
    const last = r(2, "other");
    const f: HealthFile = { version: 1, last, previous: prev, ignored: [] };
    expect(pickBase(r(3, "app"), f)).toBe(prev);
    expect(pickBase(r(3, "other"), f)).toBe(last);
    expect(pickBase(last, f)).toBeNull();
    expect(pickBase(r(3, "third"), f)).toBeNull();
  });

  it("skips incomplete runs and the run itself", () => {
    const prev = r(1, "app");
    const last = r(2, "app", false);
    const f: HealthFile = { version: 1, last, previous: prev, ignored: [] };
    expect(pickBase(last, f)).toBe(prev);
    expect(pickBase(r(3, "app"), f)).toBe(prev);
    expect(pickBase(prev, f)).toBeNull();
    expect(pickBase(r(3, "app"), null)).toBeNull();
  });
});
