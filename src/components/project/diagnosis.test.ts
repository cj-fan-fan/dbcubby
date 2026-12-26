// Plain-language connection errors (1.11.0) in both languages: every category has a title, a
// cause and at least one action; the host, port, typo suggestion and allowlist place are filled
// in; no key is missing; English has no Chinese and Chinese is Chinese.
import { afterAll, describe, expect, it } from "vitest";

import en from "@/i18n/en";
import { setDict } from "@/i18n";
import zh from "@/i18n/zh";
import type { Diagnosis, DiagnosisCategory } from "@/lib/project";
import { diagnosisText } from "./DiagnosisView";

const CJK = /[　-〿一-鿿＀-￯]/;

const d = (category: DiagnosisCategory, over: Partial<Diagnosis> = {}): Diagnosis => ({
  category,
  kind: "postgres",
  provider: null,
  endpoint: null,
  host: "localhost",
  port: 5432,
  local: true,
  suggestion: null,
  allowList: null,
  sslFirst: false,
  docs: null,
  timeoutSecs: 10,
  technical: "",
  ...over,
});

const cases: Diagnosis[] = [
  d("auth"),
  d("poolerTenant", { provider: "supabase" }),
  d("hostNotFound", { host: "ep-n111.aws.neon.tehc", suggestion: "ep-n111.aws.neon.tech", provider: "neon", local: false }),
  d("hostNotFound", { host: "n111.example.invalid", local: false }),
  d("supabasePaused", { provider: "supabase", local: false }),
  d("refused"),
  d("refused", { host: "10.0.0.5", port: 6543, local: false }),
  d("timeout", { provider: "supabase", allowList: "supabaseNetworkRestrictions", local: false, timeoutSecs: 10 }),
  d("timeout", { provider: "neon", allowList: "neonIpAllow", local: false, timeoutSecs: 30 }),
  d("ipv6Unreachable", { provider: "supabase", local: false }),
  d("ipv6Unreachable", { local: false }),
  d("sslRequired", { local: false }),
  d("databaseNotFound"),
  d("tooManyConnections"),
  d("internalHost", { provider: "railway", host: "postgres.railway.internal", local: false }),
  d("internalHost", { provider: "render", host: "dpg-n111-a", local: false }),
  d("sslOrAllowList", { provider: "neon", allowList: "neonIpAllow", sslFirst: true, local: false }),
  d("sslOrAllowList", { host: "db.n111.example", local: false }),
];

afterAll(() => setDict("zh", zh));

describe.each([
  ["zh", zh],
  ["en", en],
] as const)("connection errors in %s", (lang, dict) => {
  it("every category says what happened, why and what to do", () => {
    setDict(lang, dict as never);
    for (const c of cases) {
      const t = diagnosisText(c);
      const all = [t.title, t.cause, ...t.actions];
      expect(t.actions.length, c.category).toBeGreaterThan(0);
      for (const s of all) {
        expect(s.trim(), c.category).not.toBe("");
        expect(s, c.category).not.toMatch(/\bproject\.[a-zA-Z]+\b|\{[a-z]+\}/);
        if (lang === "en") expect(s, `${c.category}: ${s}`).not.toMatch(CJK);
      }
      if (lang === "zh") expect(t.title, c.category).toMatch(CJK);
    }
  });

  it("fills in the details", () => {
    setDict(lang, dict as never);
    expect(diagnosisText(cases[2]).actions.join(" ")).toContain("ep-n111.aws.neon.tech");
    expect(diagnosisText(cases[3]).cause).toContain("n111.example.invalid");
    expect(diagnosisText(cases[5]).cause).toContain("5432");
    expect(diagnosisText(cases[6]).cause).toContain("10.0.0.5");
    const timeout = diagnosisText(cases[7]);
    expect(timeout.cause).toContain("10");
    expect(timeout.actions.length).toBe(2);
    expect(diagnosisText(cases[8]).actions.length).toBe(3);
    expect(diagnosisText(cases[14]).cause).toContain("postgres.railway.internal");
  });

  it("tells both causes of a pg_hba refusal, the likelier first (1.11.0)", () => {
    setDict(lang, dict as never);
    const neon = diagnosisText(cases[16]);
    const own = diagnosisText(cases[17]);
    expect(neon.actions.length).toBe(2);
    expect(own.actions.length).toBe(2);
    expect(neon.actions[0]).toBe(own.actions[1]);
    expect(neon.actions[1]).toContain(dict.project.placeNeon);
  });

  it("words a local server that isn't running differently from a remote one", () => {
    setDict(lang, dict as never);
    expect(diagnosisText(cases[5]).actions[0]).not.toBe(diagnosisText(cases[6]).actions[0]);
  });
});
