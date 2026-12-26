// @vitest-environment node
// 在库里查找 (1.17.0 walk): opening the panel on a MySQL database blanked the whole window. The
// database list selector filtered out MySQL's system databases, so it handed React a new array
// on every read and React re-rendered until "Maximum update depth exceeded". The store mock
// below reads every selector twice and fails, as React does, when the two answers differ.
import { renderToStaticMarkup } from "react-dom/server";
import { beforeAll, describe, expect, it, vi } from "vitest";

import { useConnections } from "@/stores/connections";
import { findPanelWidth, useFind } from "@/stores/find";
import zh from "@/i18n/zh";
import { setDict } from "@/i18n";

const unstable: string[] = [];

vi.mock("zustand", async (original) => {
  const zustand = await original<typeof import("zustand")>();
  const { createStore } = await import("zustand/vanilla");
  const { useSyncExternalStore } = await import("react");
  type Init = import("zustand").StateCreator<unknown>;
  const make = (init: Init) => {
    const api = createStore<unknown>()(init);
    const read = (select: (s: unknown) => unknown) => {
      const a = select(api.getState());
      const b = select(api.getState());
      if (!Object.is(a, b)) unstable.push(String(select));
      return a;
    };
    const use = (select = (s: unknown) => s) =>
      useSyncExternalStore(api.subscribe, () => read(select), () => read(select));
    return Object.assign(use, api);
  };
  return { ...zustand, create: (init?: Init) => (init ? make(init) : make) };
});
vi.mock("@tauri-apps/api/event", () => ({ listen: () => Promise.resolve(() => {}) }));
vi.mock("@/lib/api", async (original) => {
  const m = await original<typeof import("@/lib/api")>();
  const api = new Proxy(m.api, { get: (t, k) => (typeof (t as Record<string | symbol, unknown>)[k] === "function" ? () => Promise.reject(new Error("n117")) : (t as Record<string | symbol, unknown>)[k]) });
  return { ...m, api };
});

const mysql = { kind: "mysql", name: "MySQL", category: "relational", implemented: true, defaultPort: 3306, systemDatabases: ["information_schema", "mysql", "performance_schema", "sys"] };

beforeAll(() => {
  setDict("zh", zh);
  useConnections.setState({
    configs: [{ id: "n117_my", name: "演示 MySQL", kind: "mysql", environment: "test", showSystemDatabases: false } as never],
    databases: { n117_my: ["information_schema", "mysql", "v117_walk", "订单😀"] },
    appInfo: { name: "DBCubby", version: "1.17.0", build: "", identifier: "dev.dbclient.desktop", drivers: [mysql], startHidden: false } as never,
    status: {},
    tunnels: {},
  } as never);
  useFind.getState().open({ connId: "n117_my", database: "v117_walk", schema: null } as never);
});

describe("find panel", () => {
  it("opens on a MySQL database: every selector answers the same twice, system databases hidden", async () => {
    const { default: FindPanel } = await import("./FindPanel");
    const html = renderToStaticMarkup(<FindPanel />);
    expect(unstable).toEqual([]);
    expect(html).toContain("v117_walk");
    expect(html).toContain("订单😀");
    expect(html).not.toContain(">information_schema<");
    expect(html).not.toContain(">mysql<");
  });
});

// 1.17.0: opened from a connection's menu before it was connected (every start
// since 1.17.0), the panel had no database: Redis searched db 0 instead of the connection's db 7
// and said nothing was there; MySQL and MongoDB showed no database list and a grey button with
// no word why.
describe("find panel opened from a connection not connected yet", () => {
  const configs = [
    { id: "n_pg", name: "PG", kind: "postgres", database: "shop", environment: "test" },
    { id: "n_my", name: "MY", kind: "mysql", database: "v117_walk", environment: "test" },
    { id: "n_mg", name: "MG", kind: "mongodb", database: "app", environment: "test" },
    { id: "n_rd", name: "RD", kind: "redis", database: "7", environment: "test" },
    { id: "n_lite", name: "LITE", kind: "sqlite", environment: "test" },
    { id: "n_my0", name: "MY0", kind: "mysql", database: "", environment: "test" },
  ];
  const render = async (id: string) => {
    const { default: FindPanel } = await import("./FindPanel");
    useFind.getState().open({ connId: id, database: useConnections.getState().defaultDatabase(id), schema: null });
    return renderToStaticMarkup(<FindPanel />);
  };
  const reason = (html: string) => /data-testid="find-blocked"[^>]*>([^<]*)</.exec(html)?.[1] ?? null;

  it("each of the five kinds: the connection's own database, only the value missing", async () => {
    useConnections.setState({ configs: configs as never, databases: {}, status: {} } as never);
    const c = useConnections.getState();
    expect(configs.map((x) => c.defaultDatabase(x.id))).toEqual(["shop", "v117_walk", "app", "db7", "main", null]);
    for (const [id, db] of [["n_pg", "shop"], ["n_my", "v117_walk"], ["n_mg", "app"], ["n_rd", "db7"], ["n_lite", null]] as const) {
      const html = await render(id);
      expect(reason(html), id).toBe(zh.find.needValue);
      if (db) expect(html, id).toContain(`<option value="${db}"`);
    }
    expect(unstable).toEqual([]);
  });

  it("no database set: says why the button is grey, while connecting, when it fails, once listed", async () => {
    const { whyBlocked } = await import("./FindPanel");
    const base = { value: "x", needsDb: true, database: null, status: undefined, listed: false };
    expect(whyBlocked({ ...base, value: "" })).toBe(zh.find.needValue);
    expect(whyBlocked(base)).toBe(zh.find.needConnect);
    expect(whyBlocked({ ...base, status: { state: "connecting" } })).toBe(zh.find.readingDatabases);
    expect(whyBlocked({ ...base, status: { state: "error", error: { message: "n117 refused" } as never } })).toBe("连不上，读不到库列表：n117 refused");
    expect(whyBlocked({ ...base, listed: true, status: { state: "connected" } })).toBe(zh.find.needDatabase);
    expect(whyBlocked({ ...base, database: "a1" })).toBeNull();
    expect(whyBlocked({ ...base, needsDb: false })).toBeNull();
    // Listed, more than one: chosen by hand, the list there to choose from.
    useConnections.setState({ configs: configs as never, databases: { n_my0: ["a1", "b2"] }, status: {} } as never);
    expect(useConnections.getState().defaultDatabase("n_my0")).toBeNull();
    const html = await render("n_my0");
    expect(html).toContain('<option value="a1"');
    expect(html).toContain('<option value="" selected="">—</option>');
  });
});

// 1.17.0 walks (Mac 2, Windows 12): the panel moved to another connection, and the results of
// the one before stayed under its name with nothing saying whose they were.
describe("results after the panel moved to another connection", () => {
  it("say which connection and database they came from", async () => {
    const { Results } = await import("./FindPanel");
    const { emptyState, reduce } = await import("@/lib/find");
    const events = [
      { type: "plan", total: 1, withoutColumns: 0, skippedColumns: [], skippedMore: 0 },
      { type: "done", table: "orders", hits: [{ kind: "column", table: "orders", column: "note", count: 1, filter: "x" }] },
      { type: "end", stopped: false },
    ] as const;
    const state = events.reduce((s, e) => reduce(s, e as never), emptyState("j"));
    const html = (searched: object) => renderToStaticMarkup(<Results state={state} searched={{ connId: "n_lite", schema: null, filtered: false, ...searched } as never} onOpen={() => {}} />);
    expect(html({ name: "示例库", database: "main", kind: "sqlite" })).toContain("示例库 的查找结果");
    expect(html({ name: "测试 PG", database: "shop", schema: "sales", kind: "postgres" })).toContain("测试 PG · shop.sales 的查找结果");
    expect(html({ name: "RD", database: "db3", kind: "redis" })).toContain("RD · db3 的查找结果");
  });

  it("opens narrower in a small window", () => {
    expect(findPanelWidth(1024)).toBeLessThan(300);
    expect(findPanelWidth(1440)).toBe(340);
  });
});
