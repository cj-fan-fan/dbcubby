// @vitest-environment node
// MySQL / MariaDB: when the owner's login can't grant SHOW VIEW, the SHOW VIEW statements of an
// agent account's sync (run last, each on its own) fail and nothing else does. The result says
// the sync went through, which statement failed, what it means for reading views and what
// gives SHOW VIEW; not that the sync failed.
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, expect, it, vi } from "vitest";

vi.mock("zustand", async (original) => {
  const zustand = await original<typeof import("zustand")>();
  const { createStore } = await import("zustand/vanilla");
  const { useSyncExternalStore } = await import("react");
  type Init = import("zustand").StateCreator<unknown>;
  const make = (init: Init) => {
    const api = createStore<unknown>()(init);
    const use = (select = (s: unknown) => s) => useSyncExternalStore(api.subscribe, () => select(api.getState()), () => select(api.getState()));
    return Object.assign(use, api);
  };
  return { ...zustand, create: (init?: Init) => (init ? make(init) : make) };
});
vi.mock("@/components/ui/dialog", async (original) => {
  const ui = await original<typeof import("@/components/ui/dialog")>();
  const { Content } = await import("@radix-ui/react-dialog");
  return { ...ui, DialogContent: ({ children }: { children: ReactNode }) => <Content>{children}</Content> };
});

import { accountResult, accountSummary } from "@/components/agent/accountResult";
import { showPlan, showResult, UsersDialogs } from "@/components/users/dialogs";
import { setDict, tr } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import type { AccountApplied, AccountPlan } from "@/lib/agent";

const grantShowView = "GRANT SHOW VIEW ON `shop`.`v_orders` TO 'agent_ro'@'%'";
const synced: AccountApplied = {
  ok: true,
  elapsedMs: 9,
  showViewFailed: 1,
  onlyShowView: false,
  steps: [
    { text: "REVOKE SELECT ON `shop`.* FROM 'agent_ro'@'%'", status: "done", elapsedMs: 1 },
    { text: "GRANT SELECT ON `shop`.`orders` TO 'agent_ro'@'%'", status: "done", elapsedMs: 1 },
    { text: grantShowView, status: "failed", elapsedMs: 1, error: { kind: "query", message: "SHOW VIEW command denied to user 'owner'@'%' for table 'v_orders'" } },
  ],
};

const shown = (out: AccountApplied) => {
  const r = accountResult(out, true, tr("agent.privilegesSynced", { user: "agent_ro" }), tr("agent.syncFailed"));
  if ("flash" in r) throw new Error(`no window: ${r.flash}`);
  void showResult({ title: r.title, message: r.message, ok: r.ok, steps: r.steps });
  return { html: renderToStaticMarkup(<UsersDialogs />), partial: r.partial };
};

afterEach(() => setDict("zh", zh));

it("says the sync went through and which SHOW VIEW wasn't granted (zh)", () => {
  setDict("zh", zh);
  const { html, partial } = shown(synced);
  expect(partial).toBe(false);
  expect(html).toContain("agent_ro 的权限已同步。");
  expect(html).not.toContain("同步失败");
  expect(html).not.toContain("只执行了一部分");
  expect(html).toContain("下面标着「失败」的 SHOW VIEW 没授上，其余语句都已生效");
  expect(html).toContain("给这个连接用的登录加上 SHOW VIEW 和 GRANT OPTION，再同步一次");
  expect(html).toContain("失败");
  expect(html).toContain("SHOW VIEW command denied");
  expect(html).toContain("GRANT SHOW VIEW ON `shop`.`v_orders`");
  // Nothing but SHOW VIEW to grant: not granted, nothing else changed.
  const only = shown({ ...synced, onlyShowView: true, steps: [synced.steps[2]] }).html;
  expect(only).toContain("SHOW VIEW 没授上");
  expect(only).toContain("别的没有改动");
  expect(only).not.toContain("已同步");
});

it("says the sync went through and which SHOW VIEW wasn't granted (en)", () => {
  setDict("en", en);
  const { html } = shown(synced);
  expect(html).toContain("Privileges of agent_ro are synced.");
  expect(html).not.toContain("Sync Failed");
  expect(html).not.toContain("only partly ran");
  expect(html).toContain("The SHOW VIEW statements marked Failed below weren’t granted; the other statements took effect");
  expect(html).toContain("give this connection’s login SHOW VIEW with GRANT OPTION, then sync again");
  expect(html).toContain("Failed");
  expect(html).toContain("GRANT SHOW VIEW ON `shop`.`v_orders`");
  const only = shown({ ...synced, onlyShowView: true, steps: [synced.steps[2]] }).html;
  expect(only).toContain("SHOW VIEW Not Granted");
  expect(only).toContain("nothing else changed");
  expect(only).not.toContain("are synced");
});

// The preview of an agent account's sync counted the notes under it as changes: an account made
// before 2.0.0, only lacking SHOW VIEW, was "2 changes, 1 statement". The change is the sync; the
// notes (what SHOW VIEW does, the columns not granted) only explain it.
it.each(["zh", "en"] as const)("%s: the preview of a sync counts the sync, not its notes", (lang) => {
  setDict(lang, lang === "zh" ? zh : (en as never));
  const plan: AccountPlan = {
    token: "t",
    user: "agent_ro",
    database: "shop",
    plan: { statements: [{ text: "GRANT SHOW VIEW ON `shop`.* TO 'agent_ro'@'%'" }], notes: [], warnings: [], errors: [], dangerous: false },
    notes: ["SHOW VIEW only lets the account see how views are written"],
    narrowed: [],
    optional: [],
  } as unknown as AccountPlan;
  const header = (p: AccountPlan) => {
    void showPlan({ plan: p.plan, connName: "walk", prod: false, typeToConfirm: null, typeLabel: "", previewOnly: false, summary: accountSummary(p, [tr("agent.syncPrivilegesSensitiveColumnsArent", { user: p.user })]), edits: 1 });
    return renderToStaticMarkup(<UsersDialogs />);
  };
  const one = tr("users.statementsPasswordsShowArentWritten", { connName: "walk", summaryCount: tr("users.changes", { changes: 1, verb: "" }), statementsCount: 1 });
  const html = header(plan);
  expect(html).toContain(one);
  for (const note of plan.notes) expect(html).toContain(note);
  // With columns left out too: still one change.
  expect(header({ ...plan, narrowed: ["shop.t"] })).toContain(one);
});
