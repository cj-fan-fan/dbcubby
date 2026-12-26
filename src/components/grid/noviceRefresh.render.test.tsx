// @vitest-environment node
// 新手界面 (1.15.0):
// - shown text wider than its column loses its end with an ellipsis (never its beginning),
//   the whole text is in the tip, and a meaning added while the table is open gives the grid
//   a new version (it redraws and measures again).
// - foreign keys' names: a lookup that failed / timed out is asked again on the next page,
//   scroll or refresh; only answers ("no such row") are kept; a display rule added to a
//   table doesn't throw the names away.
// - a foreign key column's 「显示成…」 offers no amount or time; no privilege is said so.
import { renderToStaticMarkup } from "react-dom/server";
import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

import type { BriefTable } from "@/lib/notes";
import type { TableLink } from "@/lib/types";
import { useConnections } from "@/stores/connections";
import { useNovice } from "@/stores/novice";
import type { TableTab } from "@/stores/tabs";
import zh from "@/i18n/zh";
import { setDict, tr } from "@/i18n";

import type { GridDisplay } from "./EditGrid";

// The grid library touches `document` when loaded; only its names are needed here (no grid is drawn).
vi.mock("@glideapps/glide-data-grid", () => ({ GridColumnIcon: new Proxy({}, { get: (_t, k) => String(k) }), GridCellKind: {} }));

vi.mock("zustand", async (original) => {
  const zustand = await original<typeof import("zustand")>();
  const { createStore } = await import("zustand/vanilla");
  const { useSyncExternalStore } = await import("react");
  type Init = import("zustand").StateCreator<unknown>;
  const make = (init: Init) => {
    const api = createStore<unknown>()(init);
    const use = (select = (s: unknown) => s) =>
      useSyncExternalStore(api.subscribe, () => select(api.getState()), () => select(api.getState()));
    return Object.assign(use, api);
  };
  return { ...zustand, create: (init?: Init) => (init ? make(init) : make) };
});

const replies: unknown[] = [];
const calls: { values: string[] }[][] = [];
vi.mock("@/lib/api", async (original) => {
  const m = await original<typeof import("@/lib/api")>();
  const api = new Proxy(m.api, {
    get: (t, k) => {
      if (k === "fkLabels")
        return (_c: string, _d: string, reqs: { values: string[] }[]) => {
          calls.push(reqs);
          return Promise.resolve(replies.shift());
        };
      if (k === "displayGet") return () => Promise.resolve([]);
      const v = (t as Record<string | symbol, unknown>)[k];
      return typeof v === "function" ? () => Promise.reject(new Error("n115 no backend")) : v;
    },
  });
  return { ...m, api };
});

const g = globalThis as unknown as { window?: unknown };
if (!g.window) g.window = globalThis;

const tab = { id: "t1", kind: "table", connId: "n115_c", table: { database: "shop", schema: "public", name: "r115_order" } } as unknown as TableTab;
const links: TableLink[] = [{ from: { schema: "public", name: "r115_order" }, fromColumns: ["customer_id"], to: { schema: "public", name: "r115_customer" }, toColumns: ["id"], virtual: false, name: "fk" }];
const result = { columns: [{ name: "id" }, { name: "customer_id" }, { name: "status" }], rows: [["1", "7", "1"], ["2", "8", "2"]] } as never;
const brief = (values: [string, string][]) => ({ columns: [{ name: "status", values }] }) as unknown as BriefTable;

const reply = (status: string, labels: Record<string, string> = {}) => [{ schema: "public", table: "r115_customer", keyColumn: "id", labelColumn: "name", labels, status }];

async function displayFor(b: BriefTable): Promise<GridDisplay> {
  const { useNoviceDisplay } = await import("./noviceDisplay");
  let out: GridDisplay | undefined;
  function Probe() {
    out = useNoviceDisplay({ tab, dialect: "postgres", links, brief: b, result });
    return null;
  }
  renderToStaticMarkup(<Probe />);
  return out!;
}

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

beforeAll(() => {
  setDict("zh", zh);
  useConnections.setState({ configs: [{ id: "n115_c", name: "n115_c", kind: "postgres", environment: "test" } as never], loaded: true });
  useNovice.setState({ mode: "simple", loaded: true, fkLabels: {}, plainValues: {} });
});
beforeEach(() => {
  calls.length = 0;
  replies.length = 0;
});

describe("long shown text", () => {
  it("loses its end with an ellipsis, never its beginning", async () => {
    const { fitText } = await import("./gridTheme");
    const measure = (s: string) => s.length * 10;
    const text = "已取消——仓库还没发货时客户自己取消";
    const cut = fitText(text, 116, measure); // room for 10 characters
    expect(cut.endsWith("…")).toBe(true);
    expect(cut.startsWith("已取消——")).toBe(true);
    expect(measure(cut)).toBeLessThanOrEqual(100);
    expect(fitText("已付款", 116, measure)).toBe("已付款");
  });

  it("a meaning added while the table is open gives a new version", async () => {
    const before = await displayFor(brief([["1", "已付款"]]));
    const after = await displayFor(brief([["1", "已付款"], ["2", "已取消——仓库还没发货时客户自己取消"]]));
    expect(after.text!(2, "2")).toBe("已取消——仓库还没发货时客户自己取消");
    expect(after.version).not.toBe(before.version);
  });
});

describe("names that couldn't be looked up are asked again", () => {
  it("unavailable (a lock) is not kept; the next look asks again and shows the name", async () => {
    const d = await displayFor(brief([]));
    replies.push(reply("unavailable"));
    d.onVisible?.(0, 60);
    await wait(250);
    expect(calls).toHaveLength(1);
    expect(d.side?.(1, "7")).toBeUndefined();
    // The lock is gone: scrolling (or a refresh, or the next page) asks for the same values again.
    replies.push(reply("ok", { "7": "Alice" }));
    d.onVisible?.(0, 60);
    await wait(250);
    expect(calls).toHaveLength(2);
    expect(calls[1]?.[0]?.values).toEqual(["7", "8"]);
    expect(d.side?.(1, "7")).toBe("Alice");
    // "8" was looked up and isn't there: kept, not asked again.
    d.onVisible?.(0, 60);
    await wait(250);
    expect(calls).toHaveLength(2);
  });

  it("adding a display rule to a table keeps the names; choosing a name column starts over", async () => {
    const { labelSig } = await import("./noviceDisplay");
    const none = labelSig([]);
    const withRule = labelSig([{ schema: "public", table: "r115_order", labelColumn: null, columns: { total: { kind: "money", divisor: 100, currency: "CNY" } } }]);
    expect(withRule).toBe(none);
    const chosen = labelSig([{ schema: "public", table: "r115_customer", labelColumn: "nick", columns: {} }]);
    expect(chosen).not.toBe(none);
  });
});

describe("a foreign key column: 显示成… and a missing privilege", () => {
  it("a foreign key column offers only 原样 under 显示成…", async () => {
    const { showAsChoices } = await import("./noviceDisplay");
    expect(showAsChoices(true).map((c) => c.rule)).toEqual([null]);
    expect(showAsChoices(false).some((c) => c.rule?.kind === "money")).toBe(true);
    expect(showAsChoices(false).some((c) => c.rule?.kind === "epoch")).toBe(true);
  });

  it("no privilege on the referenced table is said in the header tip", async () => {
    const d = await displayFor(brief([]));
    replies.push(reply("denied"));
    d.onVisible?.(0, 60);
    await wait(250);
    const again = await displayFor(brief([]));
    // The status is per hook instance; read it from the instance that looked it up.
    expect(d.header?.(1) ?? again.header?.(1)).toContain(tr("novice.fkDeniedTip", { table: "r115_customer" }));
  });
});

describe("a table this account may not read", () => {
  it("a table this account may not read isn't asked about again until a refresh", async () => {
    const { forgetFkDenied } = await import("@/stores/novice");
    forgetFkDenied("n115_c");
    const d = await displayFor(brief([]));
    replies.push(reply("denied"));
    d.onVisible?.(0, 60);
    await wait(250);
    expect(calls).toHaveLength(1);
    // Scrolling, and the same table opened again in another tab: no more queries, still said.
    d.onVisible?.(0, 60);
    await wait(250);
    const other = await displayFor(brief([]));
    other.onVisible?.(0, 60);
    await wait(250);
    expect(calls).toHaveLength(1);
    expect(other.header?.(1)).toContain(tr("novice.fkDeniedTip", { table: "r115_customer" }));
    // Refreshed (the privilege may be there now): asked again.
    forgetFkDenied("n115_c");
    replies.push(reply("ok", { "7": "Alice" }));
    d.onVisible?.(0, 60);
    await wait(250);
    expect(calls).toHaveLength(2);
    expect(d.side?.(1, "7")).toBe("Alice");
  });
  it("refreshing the table, refreshing the connection and connecting again forget it", async () => {
    const fs = await import("node:fs");
    const path = await import("node:path");
    const tabs = fs.readFileSync(path.join(__dirname, "../../stores/tabs.ts"), "utf8");
    expect(tabs).toMatch(/refreshTable: async \(id\) => \{[\s\S]{0,400}?forgetFkDenied\(tab\.connId\)/);
    const conns = fs.readFileSync(path.join(__dirname, "../../stores/connections.ts"), "utf8");
    expect(conns).toMatch(/\n  refresh: async[^\n]*\n[^\n]*\n\s*forgetFkDenied\(id\)/);
    expect(conns).toMatch(/\n  connect: async[\s\S]{0,200}?forgetFkDenied\(id\)/);
  });
});

describe("choosing how to show a column", () => {
  it("choosing how to show a column turns plain values on for the connection, and says so", async () => {
    const { plainValuesForRule } = await import("./noviceDisplay");
    const { useUi } = await import("@/stores/ui");
    const turned: [string, boolean][] = [];
    useUi.setState({ hint: null });
    useNovice.setState({ mode: "full", plainValues: {}, setPlainValues: async (id: string, on: boolean) => void turned.push([id, on]) } as never);
    plainValuesForRule("n115_c");
    await wait(0);
    expect(turned).toEqual([["n115_c", true]]);
    expect(useUi.getState().hint?.text).toBe(tr("novice.plainValuesTurnedOn", { toggle: tr("novice.plainValuesToggle") }));
    // Already on: nothing written, nothing said.
    useUi.setState({ hint: null });
    useNovice.setState({ plainValues: { n115_c: true } } as never);
    plainValuesForRule("n115_c");
    await wait(0);
    expect(turned).toHaveLength(1);
    expect(useUi.getState().hint).toBeNull();
    useNovice.setState({ mode: "simple", plainValues: {} } as never);
  });

  it("the toolbar's two switches report a failed save, like the cell menu", async () => {
    const fs = await import("node:fs");
    const path = await import("node:path");
    const view = fs.readFileSync(path.join(__dirname, "../tabs/TableTabView.tsx"), "utf8");
    expect(view).toContain("setFkLabels(cfg.id, !fkOn).catch(saveFailed)");
    expect(view).toContain("setPlainValues(cfg.id, !plain).catch(saveFailed)");
    expect(view).not.toMatch(/void useNovice\.getState\(\)\.set(FkLabels|PlainValues)\([^)]*\)\}/);
  });
});

describe("the 原始值 tip goes with its cell", () => {
  it("scrolling, opening the menu or leaving the grid hides it", async () => {
    const fs = await import("node:fs");
    const path = await import("node:path");
    const grid = fs.readFileSync(path.join(__dirname, "EditGrid.tsx"), "utf8");
    expect(grid).toMatch(/onVisibleRegionChanged=\{\(r\) => \{[^}]*setNoteTip\(null\);/);
    expect(grid).toMatch(/onContextMenu=\{\(e\) => \{[\s\S]{0,400}?setMenuCell\(menuTarget\.current\);[\s\S]{0,80}?setNoteTip\(null\);/);
    expect(grid).toMatch(/onMouseLeave=\{\(\) => \{\s*setHeaderTip\(null\);\s*setNoteTip\(null\);/);
  });
});
