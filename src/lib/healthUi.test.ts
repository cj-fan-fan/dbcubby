// 1.13.0 health check page: counts with the findings not listed, last time's results for
// items not checked, grouping by check, the production fix flow, lowercase relative time.
import { describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { RUN } from "@/lib/__fixtures__/health";
import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { compare, type Finding, groupByCheck, type FixPlan, type Run } from "@/lib/health";
import { type FixDeps, runFix } from "@/lib/healthFix";
import { lastRunText } from "@/lib/healthText";

const pw = (table: string): Finding => ({ check: "plaintext_password", level: "danger", target: { schema: "public", table, column: "password" } });
const fk = (table: string): Finding => ({ check: "fk_without_index", level: "warn", target: { schema: "public", table, object: `${table}_fk` } });
const run = (findings: Finding[], checks: Run["checks"], extra: Partial<Run> = {}): Run => ({ ...RUN, findings, checks, complete: true, ...extra });

describe("counts include what isn't listed", () => {
  it("200 listed + 37 more of a danger check count 237 dangers; more of a suggestion check count as suggestions", () => {
    const f = Array.from({ length: 200 }, (_, i) => pw(`t${i}`));
    const r = run([...f, fk("a")], [
      { check: "plaintext_password", status: "findings", more: 37 },
      { check: "fk_without_index", status: "findings", more: 4 },
    ]);
    const c = compare(r, null, null);
    expect(c.counts.danger).toBe(237);
    expect(c.counts.warn).toBe(5);
  });
});

describe("items not checked keep last time's findings", () => {
  const before = run([pw("a"), fk("b")], [
    { check: "plaintext_password", status: "findings" },
    { check: "fk_without_index", status: "findings" },
  ], { at: 1_765_000_000_000 });
  it("a stopped run: the findings of the checks it didn't reach are shown as last time's, with when", () => {
    const now = run([fk("b")], [
      { check: "plaintext_password", status: "notChecked", reason: "stopped" },
      { check: "fk_without_index", status: "findings" },
    ], { at: 1_765_000_100_000, complete: false });
    const c = compare(now, before, null);
    expect(c.stale.map((f) => f.target.table)).toEqual(["a"]);
    expect(c.staleAt).toBe(before.at);
    // and not "fixed"
    expect(c.fixed).toEqual([]);
  });
  it("nothing not checked, or no earlier run: no last-time list", () => {
    const now = run([], [{ check: "plaintext_password", status: "ok" }, { check: "fk_without_index", status: "ok" }], { at: 2 });
    expect(compare(now, before, null).stale).toEqual([]);
    expect(compare(before, null, null).stale).toEqual([]);
    expect(compare(before, null, null).staleAt).toBeNull();
  });
});

describe("grouped by check", () => {
  it("one group per check, in the order shown, with every finding", () => {
    const g = groupByCheck([pw("a"), pw("b"), fk("c"), pw("d")]);
    expect(g.map((x) => [x.check, x.items.length])).toEqual([["plaintext_password", 3], ["fk_without_index", 1]]);
  });
  it("6000 tables group fast", () => {
    const many = Array.from({ length: 6000 }, (_, i) => (i % 2 ? pw(`t${i}`) : fk(`t${i}`)));
    const t = performance.now();
    const g = groupByCheck(many);
    expect(performance.now() - t).toBeLessThan(500);
    expect(g.reduce((n, x) => n + x.items.length, 0)).toBe(6000);
  });
});

describe("the fix on production asks first and always runs in auto-commit", () => {
  const plan: FixPlan = { statements: ["ALTER TABLE public.t ENABLE ROW LEVEL SECURITY"], optional: null, optionalIsTemplate: false } as unknown as FixPlan;
  const deps = (prod: boolean, ok: boolean) => {
    const calls: string[] = [];
    const d: FixDeps = {
      prod,
      confirm: async (s) => (calls.push(`confirm:${s.join("|")}`), ok),
      open: () => (calls.push("open"), "tab1"),
      autoCommit: async () => void calls.push("autoCommit"),
      run: async (_, s) => void calls.push(`run:${s.length}`),
    };
    return { d, calls };
  };
  it("production: confirm first, then open, auto-commit, run", async () => {
    const { d, calls } = deps(true, true);
    expect(await runFix(plan, false, true, d)).toBe("tab1");
    expect(calls).toEqual(["confirm:ALTER TABLE public.t ENABLE ROW LEVEL SECURITY;", "open", "autoCommit", "run:1"]);
  });
  it("production, cancelled: nothing opens and nothing runs", async () => {
    const { d, calls } = deps(true, false);
    expect(await runFix(plan, false, true, d)).toBeNull();
    expect(calls).toEqual(["confirm:ALTER TABLE public.t ENABLE ROW LEVEL SECURITY;"]);
  });
  it("not production: no extra question, still auto-commit before running", async () => {
    const { d, calls } = deps(false, false);
    await runFix(plan, false, true, d);
    expect(calls).toEqual(["open", "autoCommit", "run:1"]);
  });
  it("only opening the statements (not running): no question, no run", async () => {
    const { d, calls } = deps(true, false);
    await runFix(plan, false, false, d);
    expect(calls).toEqual(["open"]);
  });
});

describe("relative time inside the sentence", () => {
  it("English: 'Last checked just now', lowercase", () => {
    setDict("en", en);
    try {
      const r = run([], [], { at: 1000, durationMs: 2000 });
      expect(lastRunText(r, 3000)).toMatch(/^Last checked just now \(/);
    } finally {
      setDict("zh", zh);
    }
  });
});

describe("'only some rows were sampled' only when sampling was cut", () => {
  it("cut → said; every row read → not said", async () => {
    const { describe: say } = await import("@/lib/healthText");
    const base = { check: "plaintext_password", level: "danger" as const, target: { schema: "public", table: "t", column: "password" } };
    setDict("en", en);
    try {
      expect(say({ ...base, facts: { sampled: 200, plain: 3, cut: true } }, { kind: "postgres" }).evidence.join(" ")).toMatch(/Only some rows were sampled/);
      expect(say({ ...base, facts: { sampled: 12, plain: 3 } }, { kind: "postgres" }).evidence.join(" ")).not.toMatch(/Only some rows were sampled/);
      const pd = { check: "personal_data", level: "warn" as const, target: { schema: "public", table: "t", column: "phone" } };
      expect(say({ ...pd, facts: { kind: "phone", sampled: 5, matched: 5 } }, { kind: "postgres" }).evidence.join(" ")).not.toMatch(/Only some rows were sampled/);
    } finally {
      setDict("zh", zh);
    }
  });
});

describe("what the API roles can reach, and fixes of several statements", () => {
  const f = (check: string, facts: Record<string, unknown>, level: "danger" | "warn" = "danger"): Finding => ({ check, level, target: { schema: "public", table: "t", object: "v" }, facts });
  const text = async (x: Finding) => {
    const { describe: say } = await import("@/lib/healthText");
    const d = say(x, { kind: "postgres" });
    return [d.title, ...d.consequence, ...d.fix, ...d.evidence].join(" | ");
  };

  it("owned by anon — RLS on or off said as it is, and the fix text matches", async () => {
    setDict("en", en);
    try {
      const off = await text(f("rls_disabled", { anon: ["SELECT"], authenticated: [], ownerRole: "anon", rlsOn: false }));
      expect(off).toMatch(/Row-level security: off, and the table is owned by anon/);
      expect(off).toMatch(/ENABLE ROW LEVEL SECURITY, FORCE ROW LEVEL SECURITY/);
      expect(off).not.toMatch(/Row-level security: on/);
      const on = await text(f("rls_disabled", { anon: ["SELECT"], authenticated: [], ownerRole: "anon", rlsOn: true }));
      expect(on).toMatch(/Row-level security: on, but the table is owned by anon/);
      expect(on).not.toMatch(/ENABLE ROW LEVEL SECURITY, FORCE/);
    } finally {
      setDict("zh", zh);
    }
    const zhOff = await text(f("rls_disabled", { anon: ["SELECT"], authenticated: [], ownerRole: "anon", rlsOn: false }));
    expect(zhOff).toMatch(/行级权限：没开，而且表的所有者是 anon/);
    const zhOn = await text(f("rls_disabled", { anon: ["SELECT"], authenticated: [], ownerRole: "anon", rlsOn: true }));
    expect(zhOn).toMatch(/行级权限：开，但表的所有者是 anon/);
  });

  it("a view handing over columns lists them; tables open anyway is no bypass", async () => {
    const cols = await text(f("rls_bypass_view", { roles: ["anon"], tables: ["public.p"], noAccessColumns: ["public.p.secret"] }));
    expect(cols).toMatch(/public\.p\.secret/);
    expect(cols).toMatch(/本来没给的列/);
    const open = await text(f("rls_bypass_view", { roles: ["anon"], tables: ["public.p"], openRlsTables: ["public.p"] }, "warn"));
    expect(open).not.toMatch(/绕过/);
    expect(open).toMatch(/用创建者的权限读表/);
    const both = await text(f("rls_bypass_view", { roles: ["anon"], tables: ["public.p", "public.q"], rlsTables: ["public.q"], openRlsTables: ["public.p"] }));
    expect(both).toMatch(/绕过了行级权限/);
  });

  it("a whole-row reference is said, in both languages", async () => {
    const facts = { roles: ["anon"], tables: ["public.p"], noAccessColumns: ["public.p.note", "public.p.secret"], wholeRowTables: ["public.p"] };
    const zhText = await text(f("rls_bypass_view", facts));
    expect(zhText).toMatch(/整行引用/);
    expect(zhText).toMatch(/可能交出这些表的全部列：public\.p/);
    expect(zhText).toMatch(/public\.p\.secret/);
    expect(await text(f("rls_bypass_view", { roles: ["anon"], tables: ["public.p"], noAccessColumns: ["public.p.secret"] }))).not.toMatch(/整行引用/);
    setDict("en", en);
    try {
      const enText = await text(f("rls_bypass_view", facts));
      expect(enText).toMatch(/whole rows .* may hand over every column of: public\.p/);
    } finally {
      setDict("zh", zh);
    }
  });

  it("policies only for other roles isn't 'restrictive only'", async () => {
    const other = await text(f("rls_no_policy", { anon: ["SELECT"], otherRolesOnly: true }, "warn"));
    expect(other).toMatch(/都是给别的角色的/);
    expect(other).not.toMatch(/限制型/);
    const restr = await text(f("rls_no_policy", { anon: ["SELECT"], restrictiveOnly: true }, "warn"));
    expect(restr).toMatch(/限制型/);
  });

  it("more than one statement runs as one BEGIN … COMMIT script; CONCURRENTLY and MySQL don't", async () => {
    const { fixScript } = await import("@/lib/healthFix");
    const plan = (statements: string[], optional?: string): FixPlan => ({ effect: "rls_enable", statements, optional, optionalIsTemplate: false }) as FixPlan;
    const two = fixScript(plan(["ALTER TABLE t ENABLE ROW LEVEL SECURITY"], 'CREATE POLICY "own rows" ON t FOR ALL TO authenticated USING (true);'), true, "postgres");
    expect(two.statements).toHaveLength(1);
    expect(two.statements[0].sql).toBe('BEGIN;\nALTER TABLE t ENABLE ROW LEVEL SECURITY;\nCREATE POLICY "own rows" ON t FOR ALL TO authenticated USING (true);\nCOMMIT;');
    expect(two.text.startsWith(two.statements[0].sql)).toBe(true);
    // The optional statement not ticked: one statement, no wrapping.
    const one = fixScript(plan(["ALTER TABLE t ENABLE ROW LEVEL SECURITY"], "CREATE POLICY p ON t USING (true)"), false, "postgres");
    expect(one.statements.map((s) => s.sql)).toEqual(["ALTER TABLE t ENABLE ROW LEVEL SECURITY;"]);
    // REVOKE + GRANT: one transaction too.
    const fn = fixScript(plan(["REVOKE EXECUTE ON FUNCTION f() FROM anon, public"], "GRANT EXECUTE ON FUNCTION f() TO authenticated"), true, "postgres");
    expect(fn.statements).toHaveLength(1);
    expect(fn.statements[0].sql).toMatch(/^BEGIN;\n.*\n.*\nCOMMIT;$/);
    const conc = fixScript(plan(["CREATE INDEX CONCURRENTLY i ON t (a)", "ANALYZE t"]), true, "postgres");
    expect(conc.statements).toHaveLength(2);
    const my = fixScript(plan(["ALTER TABLE t ADD PRIMARY KEY (id)", "ANALYZE TABLE t"]), true, "mysql");
    expect(my.statements).toHaveLength(2);
    // A policy template stays as comments after the script, not run.
    const tpl = fixScript({ ...plan(["ALTER TABLE t ENABLE ROW LEVEL SECURITY"], "-- CREATE POLICY …"), optionalIsTemplate: true }, true, "postgres");
    expect(tpl.statements).toHaveLength(1);
    expect(tpl.text).toMatch(/-- CREATE POLICY/);
  });

  it("a check cut at the sampling limit with every left-out place listed: the rest can be fixed", async () => {
    const { compare: cmp } = await import("@/lib/health");
    const before = run([pw("a"), pw("b")], [{ check: "plaintext_password", status: "findings", checked: 2, total: 3, notes: ["capped", "unseenListed"], unseen: [{ schema: "public", table: "c", column: "password" }] }], { at: 1 });
    const now = (notes: string[], unseen = [{ schema: "public", table: "b", column: "password" }]) =>
      run([], [{ check: "plaintext_password", status: "ok", checked: 2, total: 3, notes, unseen }], { at: 2 });
    expect(cmp(now(["capped", "unseenListed"]), before, null).fixed.map((x) => x.target.table)).toEqual(["a"]);
    // Without the marker (the list may be incomplete) nothing counts, as before.
    expect(cmp(now(["capped"]), before, null).fixed).toEqual([]);
    expect(cmp(now(["capped", "unseenListed", "unseenMore"]), before, null).fixed).toEqual([]);
  });
});

describe("sentences side by side", () => {
  it("no space after full-width punctuation, one space otherwise", async () => {
    const { sentences, describe: say } = await import("@/lib/healthText");
    expect(sentences(["删掉。", "这张表没开。"])).toBe("删掉。这张表没开。");
    expect(sentences(["Deleted.", "This table is off."])).toBe("Deleted. This table is off.");
    expect(sentences([])).toBe("");
    const d = say({ check: "rls_disabled", level: "danger", target: { schema: "public", table: "t" }, facts: { anon: ["SELECT"], authenticated: [], ownerRole: "anon", rlsOn: false } }, { kind: "postgres" });
    expect(d.consequence.length).toBeGreaterThan(1);
    expect(sentences(d.consequence)).not.toMatch(/。 /);
  });
});

describe("the timeout reason names both limits", () => {
  it("statement 3 s and item 10 s, zh and en", async () => {
    const { notCheckedText } = await import("@/lib/healthText");
    const c = { check: "plaintext_password", status: "notChecked", reason: "timeout" } as unknown as Parameters<typeof notCheckedText>[0];
    expect(notCheckedText(c).why).toMatch(/3 秒.*10 秒/);
    setDict("en", en);
    try {
      expect(notCheckedText(c).why).toMatch(/3 seconds a statement, 10 seconds an item/);
    } finally {
      setDict("zh", zh);
    }
  });
});
