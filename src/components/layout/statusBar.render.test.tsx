// @vitest-environment node
// 大白话 (1.15.0): in simple mode the status bar says an error plainly (the raw
// words stay in the tooltip), and the connection keeps its name: the message is what gets cut.
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

import { useConnections } from "@/stores/connections";
import { useNovice } from "@/stores/novice";
import { useTabs } from "@/stores/tabs";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict, tr } from "@/i18n";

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
vi.mock("@/lib/api", async (original) => {
  const m = await original<typeof import("@/lib/api")>();
  const api = new Proxy(m.api, { get: (t, k) => (typeof (t as Record<string | symbol, unknown>)[k] === "function" ? () => Promise.reject(new Error("n115")) : (t as Record<string | symbol, unknown>)[k]) });
  return { ...m, api };
});

const raw = "canceling statement due to lock timeout while waiting for a very long time on relation n115_order";
const tab = { id: "q1", kind: "query", connId: "n115_c", title: "q", database: "shop", sql: "", commitMode: "auto", tx: null, txBusy: false, running: false, saving: false, results: [], activeResult: 0, lastRun: null, resultEdits: [], error: { kind: "query", message: raw, code: "55P03" } };

beforeAll(() => {
  setDict("zh", zh);
  useConnections.setState({ configs: [{ id: "n115_c", name: "n115_dbclient_conn", kind: "postgres", environment: "prod" } as never], status: {}, tunnels: {} } as never);
  useTabs.setState({ tabs: [tab as never], activeId: "q1" } as never);
});
afterAll(() => useNovice.setState({ mode: "full" }));

describe("status bar errors", () => {
  it("simple mode: the plain sentence, the raw words only in the tooltip", async () => {
    useNovice.setState({ mode: "simple", loaded: true });
    const { StatusBar } = await import("./StatusBar");
    const html = renderToStaticMarkup(<StatusBar />);
    expect(html).toContain('data-testid="status-plain"');
    expect(html).toContain(tr("plain.lockTimeout"));
    expect(html).not.toContain(`[55P03] ${raw}<`);
    expect(html).toContain(`title="${raw}"`);
  });

  it("full mode: the raw error as before", async () => {
    useNovice.setState({ mode: "full", loaded: true, plainInFull: false } as never);
    const { StatusBar } = await import("./StatusBar");
    const html = renderToStaticMarkup(<StatusBar />);
    expect(html).not.toContain('data-testid="status-plain"');
    expect(html).toMatch(/\[55P03\] (<!-- -->)?canceling statement/);
  });

  it("the connection's side doesn't shrink below its name (up to half the bar); the message side is cut", async () => {
    const { StatusBar } = await import("./StatusBar");
    const html = renderToStaticMarkup(<StatusBar />);
    expect(html).toMatch(/class="flex max-w-\[50%\] min-w-0 shrink-0 items-center" data-testid="status-left"/);
    expect(html).toContain("n115_dbclient_conn");
    expect(html).toContain('class="flex min-w-0 flex-1 items-center justify-end gap-3"');
  });
});

describe("a change not run because its backup question was cancelled", () => {
  // The words say it didn't run; the code BACKUP_NOT_RUN means nothing to the reader: neither the
  // error panel's label nor the status bar shows it (as with CANCELLED).
  it.each(["zh", "en"] as const)("%s: no code shown", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    useNovice.setState({ mode: "full", loaded: true, plainInFull: false } as never);
    const message = tr("backup.notRunCancelled");
    const error = { kind: "query", message, code: "BACKUP_NOT_RUN", cancelled: true, saysStopped: false } as const;
    useTabs.setState({ tabs: [{ ...tab, error } as never], activeId: "q1" } as never);
    const { StatusBar } = await import("./StatusBar");
    const { ErrorPanel } = await import("@/components/tabs/ErrorPanel");
    for (const html of [renderToStaticMarkup(<StatusBar />), renderToStaticMarkup(<ErrorPanel error={error} />)]) {
      expect(html).toContain(message);
      expect(html).not.toContain("BACKUP_NOT_RUN");
    }
    // Another code is still shown.
    useTabs.setState({ tabs: [{ ...tab, error: { ...error, code: "BACKUP_FAILED" } } as never], activeId: "q1" } as never);
    expect(renderToStaticMarkup(<StatusBar />)).toContain("[BACKUP_FAILED]");
    expect(renderToStaticMarkup(<ErrorPanel error={{ ...error, code: "BACKUP_FAILED" }} />)).toContain("BACKUP_FAILED");
    useTabs.setState({ tabs: [tab as never], activeId: "q1" } as never);
    setDict("zh", zh);
  });
});
