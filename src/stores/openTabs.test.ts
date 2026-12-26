// 1.17.0: tabs kept for the next start come back as they were, dormant, connecting nowhere.
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => null) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

import zh from "@/i18n/zh";
import { setDict } from "@/i18n";
import type { SavedTab } from "@/lib/openTabs";
import { keepTabs, noteCursor } from "@/lib/openTabs";

import { useConnections } from "./connections";
import { restoredCursors, restoredInputs, savedTabs, useTabs } from "./tabs";

const conn = (id: string, kind: string) => ({ id, name: id, kind, host: "", port: 0, user: "", database: "", environment: "dev" }) as never;

const SAVED: SavedTab[] = [
  { kind: "query", connId: "pg", titleKey: { key: "tabs.query", params: { queryCounter: 7 } }, dbKind: "postgres", database: "shop", commitMode: "manual", text: "SELECT * FROM 客户 -- 😀", cursor: { anchor: 9, head: 14 }, txOpen: true, from: null },
  { kind: "table", connId: "pg", title: "订单", database: "shop", schema: "public", name: "订单", view: "notes", txOpen: false, from: null },
  { kind: "mongo", connId: "mg", titleKey: { key: "tabs.query", params: { queryCounter: 2 } }, dbKind: "mongodb", database: "app", text: null, notSaved: "password", cursor: null, from: null },
  { kind: "redisConsole", connId: "rd", titleKey: { key: "tabs.console", params: { consoleCounter: 1 } }, dbKind: "redis", db: 3, text: "GET k", from: null },
  { kind: "redisKey", connId: "rd", db: 3, from: null },
  { kind: "collection", connId: "mg", title: "users", database: "app", collection: "users", readOnly: false, from: null },
  { kind: "status", connId: "gone", title: "x", from: null },
  { kind: "schedules", connId: "", titleKey: { key: "layout.scheduledTasks" }, from: null },
];

describe("tabs kept for the next start", () => {
  beforeEach(() => {
    setDict("zh", zh);
    useTabs.setState({ tabs: [], activeId: null });
    useConnections.setState({ configs: [conn("pg", "postgres"), conn("mg", "mongodb"), conn("rd", "redis")] } as never);
  });

  it("come back dormant, connecting nowhere, the shown one shown", () => {
    const connect = vi.spyOn(useConnections.getState(), "connect");
    const { missing } = useTabs.getState().restoreTabs(SAVED, 1, true);
    expect(missing).toBe(1);
    const tabs = useTabs.getState().tabs;
    expect(tabs.map((t) => t.kind)).toEqual(["query", "table", "mongo", "redisConsole", "redisKey", "collection", "schedules"]);
    expect(tabs.every((t) => t.dormant)).toBe(true);
    expect(useTabs.getState().activeId).toBe(tabs[1].id);
    expect(connect).not.toHaveBeenCalled();
    const q = tabs[0];
    expect(q.kind === "query" && [q.sql, q.commitMode, q.title, q.restored]).toEqual(["SELECT * FROM 客户 -- 😀", "manual", "查询 7", { txLost: true }]);
    expect(restoredCursors.get(q.id)).toEqual({ anchor: 9, head: 14 });
    expect(tabs[2].restored).toEqual({ notSaved: "password" });
    expect(restoredInputs.get(tabs[3].id)).toBe("GET k");
    const key = tabs[4];
    expect(key.kind === "redisKey" && [key.keyNotKept, key.key, key.title]).toEqual([true, "", "db3"]);
    const t = tabs[1];
    expect(t.kind === "table" && [t.table, t.notesView, t.result, t.loading]).toEqual([{ database: "shop", schema: "public", name: "订单" }, true, null, false]);
  });

  it("are kept again as they came back (no key name, no results)", () => {
    useTabs.getState().restoreTabs(SAVED, 0, false);
    const kept = savedTabs();
    expect(kept.active).toBe(0);
    expect(kept.tabs[0]).toMatchObject({ kind: "query", text: "SELECT * FROM 客户 -- 😀", database: "shop", commitMode: "manual", txOpen: false });
    expect(kept.tabs[4]).toEqual({ kind: "redisKey", connId: "rd", db: 3, from: null });
    // A tab whose text wasn't kept says so again until it has text.
    expect(kept.tabs[2]).toMatchObject({ kind: "mongo", text: "", notSaved: "password" });
    expect(JSON.stringify(kept)).not.toContain("result");
  });

  it("come back a second time with the cursor and console line of the first (not shown in between)", () => {
    useTabs.getState().restoreTabs(SAVED, 0, false);
    const once = savedTabs();
    expect(once.tabs[0]).toMatchObject({ kind: "query", cursor: { anchor: 9, head: 14 } });
    expect(once.tabs[3]).toMatchObject({ kind: "redisConsole", text: "GET k" });
    useTabs.setState({ tabs: [], activeId: null });
    useTabs.getState().restoreTabs(once.tabs, 0, false);
    const twice = savedTabs();
    expect(twice.tabs[0]).toMatchObject({ kind: "query", cursor: { anchor: 9, head: 14 } });
    expect(twice.tabs[3]).toMatchObject({ kind: "redisConsole", text: "GET k" });
    // Moved since: the new cursor.
    noteCursor(useTabs.getState().tabs[0].id, { anchor: 2, head: 2 });
    expect(savedTabs().tabs[0]).toMatchObject({ cursor: { anchor: 2, head: 2 } });
  });

  // 1.17.0 Windows walk, list 11: "this tab had a password in it" stayed above the new text.
  it("typing in a tab whose text wasn't kept ends the line saying so, for good", () => {
    useTabs.getState().restoreTabs(SAVED, 0, true);
    const { updateSql, updateText } = useTabs.getState();
    const [q, , m, c] = useTabs.getState().tabs;
    const note = (id: string) => useTabs.getState().tabs.find((t) => t.id === id)!.restored;
    useTabs.setState({ tabs: useTabs.getState().tabs.map((t) => (t.id === q.id || t.id === c.id ? ({ ...t, restored: { ...t.restored, notSaved: "password" } } as never) : t)) });
    expect([note(q.id), note(m.id), note(c.id)]).toMatchObject([{ notSaved: "password", txLost: true }, { notSaved: "password" }, { notSaved: "password" }]);
    // Nothing typed yet (the editor hands over its empty text, a space): it stays.
    updateSql(q.id, " ");
    updateText(m.id, "");
    expect(note(q.id)?.notSaved).toBe("password");
    expect(note(m.id)?.notSaved).toBe("password");
    updateSql(q.id, "SELECT 1");
    updateText(m.id, "db.a.find()");
    updateText(c.id, "GET k");
    // The lost transaction isn't about the text: it stays until the next run.
    expect(note(q.id)).toEqual({ txLost: true });
    expect(note(m.id)).toBeUndefined();
    expect(note(c.id)).toBeUndefined();
    updateText(m.id, "");
    expect(note(m.id)).toBeUndefined();
    expect(savedTabs().tabs[2]).not.toHaveProperty("notSaved");
  });

  it("clicking one opens it", () => {
    useTabs.getState().restoreTabs(SAVED, 0, false);
    const connect = vi.spyOn(useConnections.getState(), "connect").mockResolvedValue(false);
    const coll = useTabs.getState().tabs[5];
    useTabs.getState().setActive(coll.id);
    expect(useTabs.getState().tabs[5].dormant).toBe(false);
    const q = useTabs.getState().tabs[0];
    useTabs.getState().setActive(q.id);
    expect(connect).toHaveBeenCalledWith("pg");
  });

  it("hand-overs: half a second after a change, at once when a transaction opens, cursor too", async () => {
    vi.useFakeTimers();
    const { invoke } = await import("@tauri-apps/api/core");
    const put = vi.mocked(invoke);
    put.mockClear();
    let fire = () => {};
    const k = keepTabs(() => ({ active: 0, tabs: [{ kind: "query", connId: "pg", text: "a" }] }), (fn) => ((fire = fn), () => {}));
    expect(put).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(500);
    expect(put).toHaveBeenCalledTimes(1);
    fire();
    await vi.advanceTimersByTimeAsync(500);
    // Nothing changed: not sent again.
    expect(put).toHaveBeenCalledTimes(1);
    noteCursor("x", { anchor: 1, head: 1 });
    await vi.advanceTimersByTimeAsync(500);
    await k.flush(true);
    expect(put.mock.calls.at(-1)?.[1]).toMatchObject({ final: true });
    k.stop();
    vi.useRealTimers();
  });

  it("one hand-over at a time, in order (each waits for the one before)", async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    const put = vi.mocked(invoke);
    put.mockClear();
    let text = "a";
    const order: string[] = [];
    let release: () => void = () => {};
    put.mockImplementation(async (_cmd, args) => {
      const t = (args as { put: { tabs: { text: string }[] } }).put.tabs[0].text;
      order.push(`start ${t}`);
      if (t === "a") await new Promise<void>((r) => (release = r));
      order.push(`end ${t}`);
      return null;
    });
    const k = keepTabs(() => ({ active: 0, tabs: [{ kind: "query", connId: "pg", text }] }), () => () => {});
    const first = k.flush(false);
    text = "b 客户😀";
    const second = k.flush(true);
    await Promise.resolve();
    expect(order).toEqual(["start a"]);
    release();
    await Promise.all([first, second]);
    expect(order).toEqual(["start a", "end a", "start b 客户😀", "end b 客户😀"]);
    k.stop();
    put.mockImplementation(async () => null);
  });
});
