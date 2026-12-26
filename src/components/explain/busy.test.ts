// A query plan or the AI's estimate never starts beside a save, a statement or Commit in the
// same tab: the toolbar's button is disabled then, but the menu, the shortcut and the AI reach
// them too. (The app also makes such requests wait for each other on the session; this keeps
// the tab from waiting, and from showing Stop for a plan that would stop the save.)
import { beforeEach, describe, expect, it, vi } from "vitest";

type Args = Record<string, unknown>;
const calls: string[] = [];
let env = "dev";
/** Runs while a confirmation is open, to start something else meanwhile. */
let whileAsked: (() => void) | null = null;
let asked = 0;
/** The server's answer to a plan that would run a write on production until it is allowed. */
let refuseWrites = false;

const idle = { status: "idle", statements: 0, startedAt: null, lost: false };
const PLAN = { statement: "SELECT 1", mode: "estimate", summary: { totalCost: 7, rowsOut: 1, totalMs: null, indexes: [], fullScans: [] }, issues: [], nodes: [], raw: "" };

vi.mock("@/components/ui/confirm", () => ({
  confirmAction: async () => {
    asked++;
    whileAsked?.();
    return true;
  },
  promptText: async () => "",
}));

vi.mock("@tauri-apps/api/core", async (original) => ({
  ...(await original<object>()),
  invoke: async (cmd: string, args: Args = {}) => {
    calls.push(cmd);
    switch (cmd) {
      case "list_connections":
        return [{ id: "c1", name: "shop", kind: "postgres", environment: env, host: "h", savePassword: true }];
      case "connection_places":
        return { c1: { key: "k", database: "d", label: "shop · h:5432" } };
      case "typed_passwords":
        return [];
      case "settings_get":
        return { settings: {} };
      case "open_session":
        return "s1";
      case "explain":
        if (refuseWrites && !args.allowProdWrite) throw { kind: "query", code: "EXPLAIN_PROD_WRITE", message: "writes" };
        return { plan: { ...PLAN, statement: String(args.sql) }, tx: idle };
    }
    return null;
  },
}));

vi.stubGlobal("window", globalThis);
const tick = () => new Promise((r) => setTimeout(r, 20));

const stores = async () => ({
  tabs: (await import("@/stores/tabs")).useTabs,
  conns: (await import("@/stores/connections")).useConnections,
});

async function queryTab(over: object = {}) {
  const { tabs } = await stores();
  const id = tabs.getState().newQuery({ connId: "c1", database: "d" })!;
  tabs.setState((s) => ({ tabs: s.tabs.map((t) => (t.id === id ? ({ ...t, ...over } as typeof t) : t)) }));
  await tick();
  return id;
}

async function patch(id: string, p: object) {
  const { tabs } = await stores();
  tabs.setState((s) => ({ tabs: s.tabs.map((t) => (t.id === id ? ({ ...t, ...p } as typeof t) : t)) }));
}

const st = (sql: string) => [{ sql, from: 0 }];

beforeEach(async () => {
  const { tabs, conns } = await stores();
  env = "dev";
  whileAsked = null;
  asked = 0;
  refuseWrites = false;
  calls.length = 0;
  tabs.setState({ tabs: [], activeId: null });
  conns.setState({ configs: [], places: {}, status: {}, tables: {}, schemas: {}, databases: {}, expanded: {} });
  await conns.getState().reloadConfigs();
  conns.setState({ status: { c1: { state: "connected" } } });
});

describe("a query plan", () => {
  it("doesn't start while the tab saves, a statement runs or Commit is under way", async () => {
    const { explainQuery } = await import("@/components/explain/run");
    const { tabs } = await stores();
    for (const busy of [{ saving: true }, { running: true }, { txBusy: true }]) {
      const id = await queryTab(busy);
      calls.length = 0;
      await explainQuery(id, "estimate", st("SELECT 1"));
      expect(calls, JSON.stringify(busy)).not.toContain("explain");
      expect(tabs.getState().tabs.find((t) => t.id === id)).toMatchObject(busy);
    }
    // Free again: it runs.
    const id = await queryTab();
    await explainQuery(id, "estimate", st("SELECT 1"));
    expect(calls).toContain("explain");
  });

  it("asked about on production, doesn't start when a save began while the question was open", async () => {
    const { explainQuery } = await import("@/components/explain/run");
    const { tabs } = await stores();
    env = "prod";
    await (await stores()).conns.getState().reloadConfigs();
    const id = await queryTab();
    whileAsked = () => tabs.setState((s) => ({ tabs: s.tabs.map((t) => (t.id === id ? ({ ...t, saving: true } as typeof t) : t)) }));
    await explainQuery(id, "analyze", st("SELECT 1"));
    expect(asked).toBe(1);
    expect(calls).not.toContain("explain");
    expect(tabs.getState().tabs.find((t) => t.id === id)).toMatchObject({ running: false, saving: true });
  });

  it("asked about twice on production (it would change data), doesn't start when a save began while the second question was open", async () => {
    const { explainQuery } = await import("@/components/explain/run");
    const { tabs } = await stores();
    env = "prod";
    refuseWrites = true;
    await (await stores()).conns.getState().reloadConfigs();
    const plans = () => calls.filter((c) => c === "explain").length;
    // Nothing started meanwhile: after the second question it runs, allowed.
    const free = await queryTab();
    await explainQuery(free, "analyze", st("UPDATE t SET v = 1"));
    expect(asked).toBe(2);
    expect(plans()).toBe(2);
    expect(tabs.getState().tabs.find((t) => t.id === free)).toMatchObject({ explain: { current: { plan: { statement: "UPDATE t SET v = 1" } } } });
    // A save started while the second question was open: it doesn't run again.
    const id = await queryTab();
    asked = 0;
    calls.length = 0;
    whileAsked = () => {
      if (asked === 2) tabs.setState((s) => ({ tabs: s.tabs.map((t) => (t.id === id ? ({ ...t, saving: true } as typeof t) : t)) }));
    };
    await explainQuery(id, "analyze", st("UPDATE t SET v = 1"));
    expect(asked).toBe(2);
    expect(plans()).toBe(1);
    expect(tabs.getState().tabs.find((t) => t.id === id)).toMatchObject({ running: false, saving: true });
  });
});

describe("the AI's estimate", () => {
  it("isn't made while the tab saves", async () => {
    const { estimate } = await import("@/components/ai/plan");
    const { tr } = await import("@/i18n");
    const id = await queryTab({ saving: true });
    const out = await estimate(id, "SELECT 1", "postgres" as never);
    expect(out).toMatchObject({ cost: null, rows: null, error: { message: tr("ai.tabBusyNoEstimate") } });
    expect(calls).not.toContain("explain");
    await patch(id, { saving: false });
    expect(await estimate(id, "SELECT 1", "postgres" as never)).toMatchObject({ cost: 7, rows: 1 });
  });
});
