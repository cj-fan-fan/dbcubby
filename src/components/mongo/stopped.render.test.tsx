// @vitest-environment node
// 1.18.0: a MongoDB write that was told to stop and may still be running isn't
// shown as stopped, in the panel, the strip of results or the status bar; one that ended is.
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, beforeEach, describe, expect, it, vi } from "vitest";

import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict } from "@/i18n";
import { classify } from "@/lib/plain/classify";
import { useConnections } from "@/stores/connections";
import { useNovice } from "@/stores/novice";
import { type MongoTab, useTabs } from "@/stores/tabs";

/** What the server says of the write, once the owner pressed Stop. */
let answer: Record<string, unknown> = {};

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
vi.mock("@glideapps/glide-data-grid", () => ({ CompactSelection: { empty: () => null }, GridColumnIcon: new Proxy({}, { get: (_t, k) => String(k) }), GridCellKind: {} }));
vi.stubGlobal("window", { setTimeout: () => 0, dispatchEvent: () => true });
vi.mock("@tauri-apps/api/core", async (original) => ({
  ...(await original<object>()),
  invoke: async (cmd: string) => {
    switch (cmd) {
      case "connect":
        return { serverVersion: "8", databases: ["d"] };
      case "open_session":
        return "s1";
      case "mongo_check":
        return { method: "updateMany", write: true, dangerous: false };
      case "mongo_execute":
        await useTabs.getState().cancel("m1");
        throw answer;
      default:
        return null;
    }
  },
}));

const NOT_STOPPED = {
  zh: { message: "已经叫停，但服务器没有在几秒里停下它", hint: "服务器上可能还在继续改，过一会儿再查一下数据" },
  en: { message: "It was told to stop, but the server didn’t stop it within a few seconds", hint: "The server may still be changing data; look at it again after a while" },
};

async function run(): Promise<MongoTab> {
  await useTabs.getState().runMongo("m1", [{ text: "db.c.updateMany({}, {$set: {n: 1}})", from: 0 }]);
  return useTabs.getState().tabs[0] as MongoTab;
}

/** The three places, as text: the error panel, the strip above the results, the status bar. */
async function shown(tab: MongoTab): Promise<string[]> {
  const { ErrorPanel } = await import("@/components/tabs/ErrorPanel");
  const { StatusBar } = await import("@/components/layout/StatusBar");
  const { ErrorLabel } = await import("./MongoQueryView");
  const text = (html: string) => html.replace(/<!-- -->/g, "").replace(/<[^>]*>/g, "|");
  return [<ErrorPanel error={tab.error!} />, <b><ErrorLabel error={tab.error!} /></b>, <StatusBar />].map((x) => text(renderToStaticMarkup(x)));
}

describe.each(["zh", "en"] as const)("a MongoDB write and the Stop button, %s", (lang) => {
  beforeEach(() => {
    setDict(lang, { zh, en }[lang]);
    useNovice.setState({ mode: "full", loaded: true, plainInFull: false } as never);
    useConnections.setState({ configs: [{ id: "c1", name: "m", kind: "mongodb", environment: "dev", savePassword: true }], status: { c1: { status: "connected", databases: ["d"] } }, tunnels: {} } as never);
    const tab = { id: "m1", kind: "mongo", connId: "c1", title: "q", database: "d", text: "", running: false, cancelling: false, results: [], activeResult: 0, lastRun: null, error: null, unsaved: 0, sessionId: null };
    useTabs.setState({ tabs: [tab], activeId: "m1" } as never);
  });
  afterAll(() => setDict("zh", zh));

  it("says when it isn't stopped", async () => {
    answer = { kind: "query", code: "NOT_STOPPED", ...NOT_STOPPED[lang] };
    const tab = await run();
    expect(tab).toMatchObject({ running: false, error: { cancelled: false, saysStopped: false } });
    // Simple mode has no other words for it.
    expect(classify(tab.error!, "mongodb")).toBeNull();
    const [panel, chip, bar] = await shown(tab);
    const title = { zh: "没有停住", en: "Not stopped" }[lang];
    expect(panel).toContain(`|${title}|`);
    expect(panel).toContain(NOT_STOPPED[lang].hint);
    expect(chip).toContain(`|${title}|`);
    expect(bar).toContain(`|${NOT_STOPPED[lang].message}|`);
    for (const t of [panel, chip, bar]) expect(t).not.toMatch(/已停止|\|Stopped/);
  });

  it("says when it is", async () => {
    answer = { kind: "query", code: "CANCELLED", message: "x" };
    const tab = await run();
    expect(tab.error).toMatchObject({ cancelled: true, saysStopped: true });
    const [panel, chip] = await shown(tab);
    expect(panel).toContain({ zh: "|已停止执行|", en: "|Stopped|" }[lang]);
    expect(chip).toContain({ zh: "|已停止|", en: "|Stopped|" }[lang]);
  });
});
