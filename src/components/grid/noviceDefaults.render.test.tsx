// @vitest-environment node
// 新手界面 (1.15.0): full mode keeps 1.14.0's grid. An
// upgraded user (full mode, nothing switched) opening a table sees the stored values (a value's
// meaning still on hover, from the notes) and no lookup of foreign keys' names is sent. The
// toolbar switches turn each on with one click, remembered per connection. Simple mode: both
// on, names off on production.
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

import type { BriefTable } from "@/lib/notes";
import type { TableLink } from "@/lib/types";
import { useConnections } from "@/stores/connections";
import { fkLabelsOn, plainValuesOn, useNovice } from "@/stores/novice";
import type { TableTab } from "@/stores/tabs";
import zh from "@/i18n/zh";
import { setDict } from "@/i18n";

import type { GridDisplay } from "./EditGrid";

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

const calls: { fkLabels: unknown[][]; setPlain: unknown[][] } = { fkLabels: [], setPlain: [] };
vi.mock("@/lib/api", async (original) => {
  const m = await original<typeof import("@/lib/api")>();
  const api = new Proxy(m.api, {
    get: (t, k) => {
      if (k === "fkLabels")
        return (...a: unknown[]) => {
          calls.fkLabels.push(a);
          return Promise.resolve([{ schema: "public", table: "n115_customers", keyColumn: "id", labelColumn: "name", labels: { "7": "Alice" }, status: "ok" }]);
        };
      if (k === "displayGet") return () => Promise.resolve([]);
      if (k === "noviceSetPlainValues")
        return (...a: unknown[]) => {
          calls.setPlain.push(a);
          return Promise.resolve(null);
        };
      const v = (t as Record<string | symbol, unknown>)[k];
      return typeof v === "function" ? () => Promise.reject(new Error("n115 no backend")) : v;
    },
  });
  return { ...m, api };
});

const g = globalThis as unknown as { window?: unknown };
if (!g.window) g.window = globalThis;

const conn = (id: string, environment: "prod" | "test") => ({ id, name: id, kind: "postgres", environment, host: "localhost", port: 5432, user: "u", database: "shop" });

const tab = (connId: string) =>
  ({
    id: `t_${connId}`,
    kind: "table",
    connId,
    table: { database: "shop", schema: "public", name: "n115_orders" },
  }) as unknown as TableTab;

const links: TableLink[] = [{ from: { schema: "public", name: "n115_orders" }, fromColumns: ["customer_id"], to: { schema: "public", name: "n115_customers" }, toColumns: ["id"], virtual: false, name: "fk" }];
const brief = { columns: [{ name: "status", values: [["1", "已付款"]] }] } as unknown as BriefTable;
const result = { columns: [{ name: "id" }, { name: "customer_id" }, { name: "status" }], rows: [["1", "7", "1"]] } as never;

async function displayFor(connId: string): Promise<GridDisplay | undefined> {
  const { useNoviceDisplay } = await import("./noviceDisplay");
  let out: GridDisplay | undefined;
  function Probe() {
    out = useNoviceDisplay({ tab: tab(connId), dialect: "postgres", links, brief, result });
    return null;
  }
  renderToStaticMarkup(<Probe />);
  return out;
}

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

beforeAll(() => {
  setDict("zh", zh);
  useConnections.setState({ configs: [conn("n115_dev", "test") as never, conn("n115_prod", "prod") as never], loaded: true });
});
beforeEach(() => {
  calls.fkLabels = [];
  calls.setPlain = [];
});
afterAll(() => useNovice.setState({ mode: "full", fkLabels: {}, plainValues: {} }));

describe("defaults by mode", () => {
  it("full mode, upgraded, nothing switched: stored values and no names lookup", async () => {
    useNovice.setState({ mode: "full", loaded: true, fkLabels: {}, plainValues: {} });
    const cfg = useConnections.getState().configs[0];
    expect(fkLabelsOn(useNovice.getState(), cfg)).toBe(false);
    expect(plainValuesOn(useNovice.getState(), cfg)).toBe(false);
    const d = await displayFor("n115_dev");
    expect(d).toBeDefined();
    expect(d!.text!(2, "1")).toBeUndefined(); // the stored 1, not 已付款
    expect(d!.side?.(1, "7")).toBeUndefined();
    d!.onVisible?.(0, 60);
    await wait(250);
    expect(calls.fkLabels).toHaveLength(0);
  });

  it("full mode: one click on each switch, remembered for that connection only", async () => {
    useNovice.setState({ mode: "full", fkLabels: { n115_dev: true }, plainValues: { n115_dev: true } });
    const d = await displayFor("n115_dev");
    expect(d!.text!(2, "1")).toBe("已付款");
    d!.onVisible?.(0, 60);
    await wait(250);
    expect(calls.fkLabels).toHaveLength(1);
    // Another connection keeps the default.
    const other = useConnections.getState().configs[1];
    expect(fkLabelsOn(useNovice.getState(), other)).toBe(false);
    expect(plainValuesOn(useNovice.getState(), other)).toBe(false);
  });

  it("simple mode: both on, names off on production", async () => {
    useNovice.setState({ mode: "simple", fkLabels: {}, plainValues: {} });
    const [dev, prod] = useConnections.getState().configs;
    expect(fkLabelsOn(useNovice.getState(), dev)).toBe(true);
    expect(plainValuesOn(useNovice.getState(), dev)).toBe(true);
    expect(fkLabelsOn(useNovice.getState(), prod)).toBe(false);
    expect(plainValuesOn(useNovice.getState(), prod)).toBe(true);
    const d = await displayFor("n115_dev");
    expect(d!.text!(2, "1")).toBe("已付款");
    d!.onVisible?.(0, 60);
    await wait(250);
    expect(calls.fkLabels).toHaveLength(1);
    // Production in simple mode: values in plain words, no names lookup.
    calls.fkLabels = [];
    const p = await displayFor("n115_prod");
    expect(p!.text!(2, "1")).toBe("已付款");
    p!.onVisible?.(0, 60);
    await wait(250);
    expect(calls.fkLabels).toHaveLength(0);
  });
});
