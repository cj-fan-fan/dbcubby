import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { RUN } from "@/lib/__fixtures__/health";
import { compare, type Finding, findingKey, type HealthFile, pickBase, type Run } from "@/lib/health";
import { checkNotes, describe as say, markdown, notCheckedText, sentences } from "@/lib/healthText";

type Check = Run["checks"][number];

const inEn = <T,>(fn: () => T): T => {
  setDict("en", en);
  try {
    return fn();
  } finally {
    setDict("zh", zh);
  }
};
afterEach(() => setDict("zh", zh));

const pw = (table: string): Finding => ({ check: "plaintext_password", level: "danger", target: { schema: "public", table, column: "password" } });
const run = (at: number, findings: Finding[], checks: Check[]): Run => ({ ...RUN, at, findings, checks, complete: true });
const found = (checked = 3): Check => ({ check: "plaintext_password", status: "findings", checked, total: checked });
const timedOut: Check = { check: "plaintext_password", status: "notChecked", reason: "timeout" };

// The count reads as its own sentence, and only once.
describe("count notes", () => {
  const checks: Check[] = [
    { check: "pg_hba_trust", status: "ok", checked: 6, facts: { localTrust: 6 } },
    { check: "plaintext_password", status: "findings", checked: 12, total: 15, notes: ["partial"], facts: { failed: 3 } },
    { check: "fk_without_index", status: "ok", checked: 60, total: 80, notes: ["capped"] },
    { check: "no_primary_key", status: "ok", checked: 1 },
    ...RUN.checks,
  ];

  it("zh: no 处 + space + Chinese, one count at most", () => {
    for (const c of checks) {
      const s = sentences(checkNotes(c));
      expect(s, c.check).not.toMatch(/处 [一-鿿]/);
      expect((s.match(/查了/g) ?? []).length, c.check).toBeLessThanOrEqual(1);
    }
    expect(sentences(checkNotes(checks[0]))).toBe("查了 6 处。只对本机放行的 trust 行有 6 条（本机开发常见），没报。");
    expect(sentences(checkNotes(checks[1]))).toMatch(/^查了 12 \/ 15 处。有一部分没能看/);
  });

  it("en: no places + space + capital, one count at most", () => {
    inEn(() => {
      for (const c of checks) {
        const s = sentences(checkNotes(c));
        expect(s, c.check).not.toMatch(/places? [A-Z]/);
        expect(s, c.check).not.toMatch(/of \d+ [A-Z]/);
        expect((s.match(/Checked/g) ?? []).length, c.check).toBeLessThanOrEqual(1);
      }
      expect(sentences(checkNotes(checks[0]))).toMatch(/^Checked 6 places\. 6 trust lines/);
      expect(sentences(checkNotes(checks[1]))).toMatch(/^Checked 12 of 15\. Part of it/);
      expect(sentences(checkNotes(checks[3]))).toMatch(/^Checked 1 place\.$/);
    });
  });
});

// The export says what the page says.
describe("Markdown export", () => {
  const before = run(1, [pw("staff"), pw("members")], [found(2)]);
  const now = run(2, [], [{ ...timedOut, facts: { failed: 2 } }, { check: "pg_hba_trust", status: "ok", checked: 6, facts: { localTrust: 6 } }]);
  const md = (c = compare(now, before, null)) => markdown("n113", now, c, new Map(), (f) => findingKey(f.check, f.target));

  it("a sampling timeout keeps last time's plaintext passwords in the export", () => {
    const c = compare(now, before, null);
    expect(c.stale.length).toBe(2);
    const text = md(c);
    expect(text).toContain("## 上次的结果（");
    expect(text).toMatch(/staff/);
    expect(text).toMatch(/members/);
    const lastIdx = text.indexOf("## 上次的结果");
    expect(text.indexOf("staff")).toBeGreaterThan(lastIdx);
  });

  it("not checked carries the check notes; OK uses sentences and one count", () => {
    const text = md();
    expect(text).toMatch(/没在时限内查完.*有 2 列没能抽样。/);
    expect(text).toContain("查了 6 处。只对本机放行的 trust 行");
    expect(text).not.toMatch(/。 /);
  });

  it("English export: same sections, no run-on counts", () => {
    inEn(() => {
      const text = md();
      expect(text).toContain("## Last time’s results (");
      expect(text).toContain("Checked 6 places. 6 trust lines");
      expect(text).toMatch(/2 columns couldn’t be sampled\./);
    });
  });
});

// An old problem found again after a timeout isn't "new".
describe("new only where the base really looked", () => {
  const a = run(1, [pw("a01"), pw("a02")], [found()]);
  const b = run(2, [], [timedOut]);
  const c2 = run(3, [], [timedOut]);

  it("E: one timeout, then found again: not new", () => {
    const e = run(3, [pw("a01"), pw("a02")], [found()]);
    const file: HealthFile = { version: 1, last: b, previous: a, ignored: [] };
    const base = pickBase(e, file);
    expect(base).toBe(b);
    expect(compare(e, base, file).fresh.size).toBe(0);
  });

  it("D: two timeouts, then found again: not new", () => {
    const d = run(4, [pw("a01"), pw("a02")], [found()]);
    const file: HealthFile = { version: 1, last: c2, previous: b, ignored: [] };
    const base = pickBase(d, file);
    expect(base).toBe(c2);
    expect(compare(d, base, file).fresh.size).toBe(0);
  });

  it("the base looked and didn't find it: new; the base couldn't look at that place: not new", () => {
    const next = run(2, [pw("a01"), pw("a02"), pw("a03")], [found()]);
    expect([...compare(next, a, null).fresh]).toEqual([findingKey("plaintext_password", pw("a03").target)]);
    const partBase = run(1, [pw("a01")], [{ check: "plaintext_password", status: "findings", checked: 2, total: 3, notes: ["partial"], unseen: [{ schema: "public", table: "a03" }] }]);
    const fresh = compare(next, partBase, null).fresh;
    expect(fresh.has(findingKey("plaintext_password", pw("a03").target))).toBe(false);
    expect(fresh.has(findingKey("plaintext_password", pw("a02").target))).toBe(true);
  });
});

// Policies already on the table, RLS off — the card says so.
describe("existing policies with RLS off", () => {
  const f: Finding = { check: "rls_disabled", level: "danger", target: { schema: "public", table: "t" }, facts: { anon: ["SELECT"], authenticated: [], policies: 1, policyNames: ["own rows"] } };
  it("zh and en evidence", () => {
    expect(say(f, { kind: "postgres" }).evidence).toContain("表上已经有 1 条策略，但行级权限没开，策略现在不起作用");
    inEn(() => expect(say(f, { kind: "postgres" }).evidence).toContain("The table already has 1 policy, but row-level security is off, so it does nothing yet"));
    expect(say({ ...f, facts: { anon: ["SELECT"], authenticated: [] } }, { kind: "postgres" }).evidence.join()).not.toContain("已经有");
  });
});

// One column, singular.
describe("one column in English", () => {
  const view = (cols: string[]): Finding => ({ check: "rls_bypass_view", level: "danger", target: { schema: "public", table: "v", object: "v" }, facts: { tables: ["public.t"], roles: ["anon"], noAccessColumns: cols } });
  it("the column … it wasn’t given / the columns …", () => {
    inEn(() => {
      expect(say(view(["public.t.secret"]), { kind: "postgres" }).consequence[0]).toMatch(/gets the column public\.t\.secret it wasn’t given\./);
      expect(say(view(["public.t.a", "public.t.b"]), { kind: "postgres" }).consequence[0]).toMatch(/gets the columns .* it wasn’t given\./);
    });
  });
});

// A lock wait is one of the reasons.
describe("timeout reason mentions locks", () => {
  it("zh and en", () => {
    const c = { check: "plaintext_password", status: "notChecked", reason: "timeout" } as Check;
    expect(notCheckedText(c).why).toContain("或者表被锁住了");
    inEn(() => expect(notCheckedText(c).why).toContain("or a table is locked"));
  });
});
