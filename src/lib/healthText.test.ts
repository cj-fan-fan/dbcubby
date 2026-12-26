import { afterAll, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { loadLang } from "@/i18n";
import en from "@/i18n/en";
import { FINDINGS, NOT_FOR_AI, RUN } from "@/lib/__fixtures__/health";
import { compare, findingKey, type HealthFile, type Run } from "@/lib/health";
import { aiText, checkName, checkNotes, describe as describeFinding, effectText, markdown, mdName, notCheckedText, primaryKeyFailure, stepName } from "@/lib/healthText";

const CJK = /[　-〿一-鿿＀-￯]/;
/** A key that fell through (tr returns the key itself) or a placeholder left unfilled. */
const LEAK = /\bhealth\.[a-z_A-Z]+|\{[a-zA-Z]+\}/;

const plan = { effect: "rls_enable" as const, statements: ['ALTER TABLE "public"."profiles" ENABLE ROW LEVEL SECURITY'], optional: 'CREATE POLICY "own rows" ON "public"."profiles" FOR ALL TO authenticated USING (auth.uid() = "user_id")', optionalIsTemplate: false };

function allTexts(): string[] {
  const out: string[] = [];
  for (const f of FINDINGS) {
    const d = describeFinding(f, { kind: f.check.startsWith("sqlite") ? "sqlite" : RUN.kind });
    out.push(d.title, ...d.consequence, ...d.fix, ...d.evidence, d.where);
  }
  for (const c of RUN.checks) {
    out.push(checkName(c.check), ...checkNotes(c));
    if (c.status === "notChecked") out.push(notCheckedText(c).why, notCheckedText(c).how);
  }
  for (const s of ["pgContext", "pgRls", "sample", "backup", "redisPersistence"]) out.push(stepName(s));
  for (const e of ["rls_enable", "policy_add", "invoker", "revoke", "index", "index_locking", "primary_key", "primary_key_rewrite"]) out.push(effectText(e));
  return out;
}

describe("health check texts", () => {
  afterAll(() => loadLang("zh"));

  it("every finding has a title, a consequence and (known checks) a fix, in both languages", async () => {
    for (const lang of ["zh", "en"] as const) {
      await loadLang(lang);
      for (const f of FINDINGS) {
        const d = describeFinding(f, { kind: RUN.kind });
        expect(d.title, f.check).not.toBe("");
        expect(d.consequence.length, f.check).toBeGreaterThan(0);
        if (f.check !== "some_future_check") expect(d.fix.length, f.check).toBeGreaterThan(0);
      }
      for (const t of allTexts()) {
        expect(t, t).not.toMatch(LEAK);
        if (lang === "en") expect(t, t).not.toMatch(CJK);
      }
    }
  });

  it("names every known check, step and reason (no raw codes)", async () => {
    await loadLang("en");
    const known = new Set(Object.keys(en.health).filter((k) => k.startsWith("name_")).map((k) => k.slice(5)));
    for (const c of known) expect(checkName(c)).not.toBe(c);
    expect(checkName("x_future")).toBe("x_future");
    expect(notCheckedText({ check: "x", status: "notChecked", reason: "something_new" as never }).why).toMatch(/doesn’t recognize/);
    // Every check the backend can report has a name.
    for (const f of FINDINGS.filter((f) => f.check !== "some_future_check")) expect(known.has(f.check), f.check).toBe(true);
  });

  it("plain words carry the facts", async () => {
    await loadLang("zh");
    const by = (check: string, i = 0) => describeFinding(FINDINGS.filter((f) => f.check === check)[i], { kind: "postgres" });
    expect(by("rls_disabled").title).toBe("表 profiles 没开行级权限，任何人都能读写");
    expect(by("rls_disabled").evidence).toContain("这张表里有邮箱列（email），谁都能拿到你的用户邮箱列表");
    expect(by("rls_disabled", 1).title).toContain("任何登录用户");
    expect(by("plaintext_password").evidence[0]).toBe("抽样 200 行，37 行不像哈希");
    expect(by("personal_data").evidence).toContain("抽样 200 行里 180 行像手机号");
    expect(by("service_role_in_frontend").title).toBe("src/lib/supabase.ts 第 3 行有 service_role key，会被打包进前端");
    expect(by("rls_policy_always_true").title).toBe("策略 anyone inserts 让任何人（不用登录）都能新增表 orders");
    await loadLang("en");
    expect(describeFinding(FINDINGS[0], { kind: "postgres" }).title).toBe("Table profiles has RLS off: anyone can read and write it");
    expect(describeFinding(FINDINGS.find((f) => f.check === "sqlite_foreign_keys_off")!, { kind: "sqlite" }).title).toBe(
      "The database has 3 foreign keys, but SQLite doesn’t check them by default",
    );
  });

  it("the AI text has no account names, addresses or bind settings, and names the migrations", async () => {
    for (const lang of ["zh", "en"] as const) {
      await loadLang(lang);
      for (const f of FINDINGS) {
        const text = aiText(f, RUN, f.check === "rls_disabled" ? plan : null);
        for (const s of NOT_FOR_AI) expect(text, `${f.check}: ${s}`).not.toContain(s);
        expect(text).toContain("supabase, prisma");
        expect(text).not.toMatch(LEAK);
      }
    }
    const t = aiText(FINDINGS[0], RUN, plan);
    expect(t).toContain('ALTER TABLE "public"."profiles" ENABLE ROW LEVEL SECURITY;');
    expect(t).toContain("CREATE POLICY");
    const none = aiText(FINDINGS[0], { ...RUN, migrations: [] }, null);
    expect(none).toMatch(/supabase migration new/);
  });

  it("the Markdown export groups by level, escapes names and keeps out nothing secret", async () => {
    await loadLang("en");
    const file: HealthFile = { version: 1, last: RUN, previous: null, ignored: [{ check: "no_primary_key", target: { table: "log" }, at: 1 }] };
    const c = compare(RUN, null, file);
    const md = markdown("n113 *prod*", RUN, c, new Map([[findingKey("rls_disabled", FINDINGS[0].target), plan]]), (f) => findingKey(f.check, f.target));
    expect(md).toMatch(/^# Database Health Check · n113 \\\*prod\\\*/);
    expect(md).toContain("## Danger (");
    expect(md).toContain("## Suggestion (");
    expect(md).toContain("## Not Checked (");
    expect(md).toContain("## Ignored (1)");
    expect(md).toContain("```sql");
    expect(md).not.toMatch(LEAK);
    expect(md).not.toMatch(CJK);
    expect(mdName("a_b*c")).toBe("a\\_b\\*c");
  });
});

describe("new and fixed", () => {
  const f = (check: string, table: string) => ({ check, level: "warn" as const, target: { schema: "public", table } });
  const run = (findings: ReturnType<typeof f>[], checks: Run["checks"], complete = true): Run => ({ ...RUN, findings, checks, complete });

  it("marks findings the previous complete run didn't have, and fixed ones only when looked at again", () => {
    const before = run([f("no_primary_key", "a"), f("no_primary_key", "b"), f("rls_disabled", "c")], [{ check: "no_primary_key", status: "findings" }, { check: "rls_disabled", status: "findings" }]);
    const now = run([f("no_primary_key", "b"), f("no_primary_key", "d")], [{ check: "no_primary_key", status: "findings" }, { check: "rls_disabled", status: "notChecked", reason: "timeout" }]);
    const c = compare(now, before, null);
    expect([...c.fresh]).toEqual([findingKey("no_primary_key", { schema: "public", table: "d" })]);
    // "a" is gone and its check ran; "c"'s check wasn't checked this time: not fixed.
    expect(c.fixed.map((x) => x.target.table)).toEqual(["a"]);
    expect(c.counts).toEqual({ danger: 0, warn: 2, ok: 0, notChecked: 1 });
  });

  it("a check cut at the finding limit doesn't count its missing findings as fixed", () => {
    const before = run([f("no_primary_key", "a")], [{ check: "no_primary_key", status: "findings" }]);
    const now = run([f("no_primary_key", "b")], [{ check: "no_primary_key", status: "findings", more: 3 }]);
    expect(compare(now, before, null).fixed).toEqual([]);
  });

  it("an unknown status is never OK; ignored findings aren't counted", () => {
    const now = run([f("no_primary_key", "a")], [{ check: "x", status: "other" }, { check: "no_primary_key", status: "findings" }]);
    const file: HealthFile = { version: 1, last: now, previous: null, ignored: [{ check: "no_primary_key", target: { schema: "public", table: "a" }, at: 1 }] };
    const c = compare(now, null, file);
    expect(c.notChecked.map((x) => x.check)).toEqual(["x"]);
    expect(c.findings).toEqual([]);
    expect(c.ignored.length).toBe(1);
    expect(c.counts.warn).toBe(0);
  });
});

// 1.13.0: a failed primary-key fix gets one plain sentence (real server texts).
describe("primary key fix failures", () => {
  it("duplicates and empty values, PostgreSQL and MySQL; anything else is left alone", async () => {
    await loadLang("en");
    const dup = [
      { code: "23505", message: 'could not create unique index "n113_pkt_pkey"' },
      { code: "1062 (23000)", message: "Duplicate entry '1' for key 'n113_pkt.PRIMARY'" },
    ];
    const nul = [
      { code: "23502", message: 'column "id" of relation "n113_pkt" contains null values' },
      { code: "1138 (22004)", message: "Invalid use of NULL value" },
    ];
    for (const e of dup) expect(primaryKeyFailure(e, "id")).toMatch(/duplicate/);
    for (const e of nul) expect(primaryKeyFailure(e, "id")).toMatch(/empty values/);
    expect(primaryKeyFailure({ code: "42501", message: "must be owner of table n113_pkt" }, "id")).toBeNull();
    expect(primaryKeyFailure({ code: "55P03", message: "canceling statement due to lock timeout" }, null)).toBeNull();
  });
});
