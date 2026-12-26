// @vitest-environment node
// The line above a tab whose connection leads elsewhere now, in both languages: only content
// tabs have 刷新, an editor has the line only while an old result is shown.
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, describe, expect, it, vi } from "vitest";

import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict } from "@/i18n";

vi.mock("@tauri-apps/api/core", async (original) => ({ ...(await original<object>()), invoke: async () => null }));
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

const A = { key: "ka", database: "d1", label: "shop · a:5432" };
const B = { key: "kb", database: "d1", label: "shop · b:5432" };
const base = { id: "t", title: "t", connId: "c1", sessionId: null, error: null };
const noEdits = { updates: {}, inserts: [], deletes: {} };
const table = (o: object) => ({ ...base, kind: "table", from: A, table: { database: "d1", schema: null, name: "t" }, edits: noEdits, ...o });
const query = (o: object) => ({ ...base, kind: "query", from: A, database: "d1", results: [], resultEdits: [], ...o });
const result = (place: object) => ({ isQuery: true, columns: [], rows: [], place });

async function html(tab: object, now: object) {
  const { useConnections } = await import("@/stores/connections");
  const { PlaceBanner } = await import("./PlaceBanner");
  useConnections.setState({ places: { c1: now } as never });
  return renderToStaticMarkup(<PlaceBanner tab={tab as never} />);
}

afterAll(() => setDict("zh", zh));

it("only 放弃 works while the content is of another place, and the buttons say why", async () => {
  const { EditActions } = await import("./EditActions");
  const { useConnections } = await import("@/stores/connections");
  const { blockedWhy } = await import("@/stores/tabs");
  const none = () => {};
  const bar = (now: object) => {
    useConnections.setState({ places: { c1: now } as never });
    const blocked = blockedWhy(table({}) as never, now as never);
    const h = renderToStaticMarkup(
      <EditActions busy={false} saving={false} count={2} canUndo canRedo manual={false} onUndo={none} onRedo={none} onPreview={none} onDiscard={none} onSave={none} blocked={blocked} />,
    );
    const buttons = h.match(/<button[\s\S]*?<\/button>/g)!;
    return { h, off: buttons.map((b) => / disabled=""/.test(b)), discard: buttons.findIndex((b) => b.includes(zh.tabs.discard)) };
  };
  setDict("zh", zh);
  expect(bar(A).off).toEqual([false, false, false, false, false]);
  const moved = bar(B);
  expect(moved.off).toEqual([0, 1, 2, 3, 4].map((i) => i !== moved.discard));
  expect(moved.h.split(`title="${zh.tabs.refreshFirst}"`)).toHaveLength(5);
  // The icon buttons keep their names.
  expect(moved.h.match(/aria-label="/g)).toHaveLength(2);
});

it("a confirmation that changes no data doesn't say it does", async () => {
  const { confirmSummary } = await import("@/components/ui/confirm");
  expect(confirmSummary({ tone: "danger" })).toBe(zh.plain.confirmDanger);
  expect(confirmSummary({ tone: "danger", summary: null })).toBeNull();
});

describe.each([
  ["zh", zh, "这个连接已经改到", "刷新", "没保存"],
  ["en", en, "This connection now leads to", "Refresh", "Unsaved changes: 1"],
] as const)("%s", (lang, dict, line, refresh, unsaved) => {
  it("content tabs say both places and offer to refresh", async () => {
    setDict(lang, dict as never);
    const h = await html(table({ edits: { ...noEdits, deletes: { x: [] } } }), B);
    for (const s of [line, A.label, B.label, refresh, unsaved, "<button"]) expect(h).toContain(s);
    expect(await html(table({}), A)).toBe("");
    // Only the default database changed: this tab names its own.
    expect(await html(table({}), { ...A, database: "d2" })).toBe("");
  });

  it("an editor only while an old result is shown, without a button", async () => {
    setDict(lang, dict as never);
    expect(await html(query({}), B)).toBe("");
    const h = await html(query({ results: [result(A)] }), B);
    expect(h).toContain(line);
    expect(h).not.toContain("<button");
    expect(await html(query({ results: [result(B)] }), B)).toBe("");
    expect(await html(query({ pinned: [{ id: "p", at: 1, result: result(A) }] }), B)).toContain(line);
    // A tab without a database of its own: the default one is part of the place, and named.
    const d = await html(query({ database: null, results: [result(A)] }), { ...A, database: "d2" });
    expect(d).toContain("a:5432 · d1");
    expect(d).toContain("a:5432 · d2");
  });
});
