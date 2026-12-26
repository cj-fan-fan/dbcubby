// A table tab whose changes are being saved: nothing reads the table meanwhile (on PostgreSQL a
// read beside the save waits for it, and could show rows from before it). A reload asked for by
// something else (an import, test data) waits until the save is over, it isn't dropped; and the
// question about unsaved changes asked meanwhile follows the save.
import { beforeEach, describe, expect, it, vi } from "vitest";

type Args = Record<string, unknown>;

const calls: string[] = [];
let n = 0;
/** The next saves wait for `open`; `fail` makes them fail. */
let gate: { wait: Promise<void>; open: () => void } | null = null;
let fail = false;
const hold = () => {
  let open = () => {};
  const wait = new Promise<void>((r) => (open = r));
  gate = { wait, open };
  return gate;
};

const idle = { status: "idle", statements: 0, startedAt: null, lost: false };
const PLACE = { key: "k", database: "d", label: "shop · a:5432" };

vi.mock("@tauri-apps/api/core", async (original) => ({
  ...(await original<object>()),
  invoke: async (cmd: string, args: Args = {}) => {
    calls.push(cmd);
    switch (cmd) {
      case "list_connections":
        return [{ id: "c1", name: "shop", kind: "postgres", environment: "dev", host: "a", savePassword: true }];
      case "connection_places":
        return { c1: PLACE };
      case "typed_passwords":
        return [];
      case "settings_get":
        return { settings: { previewBeforeSave: false, placeholders: true } };
      case "open_session":
        return `s${++n}`;
      case "table_meta":
        return { key: { kind: "primary", columns: ["id"] }, columns: [{ name: "id" }], readOnly: null };
      case "fetch_page":
        return { columns: [{ name: "id" }], rows: [["5"], ["6"]], hasMore: true, isQuery: true, elapsedMs: 1, rowsAffected: null };
      case "count_rows":
        return 2;
      case "table_save": {
        await gate?.wait;
        if (fail) throw { kind: "query", message: "duplicate key" };
        return { tx: idle, committed: true, statements: 1, rows: [], groups: [], applied: [], elapsedMs: 1 };
      }
    }
    void args;
    return null;
  },
}));

/** What the question about unsaved changes was asked with, and showed afterwards. */
const opened: string[][] = [];
const shown: (string[] | null)[] = [];
let answer: (choice: string) => void = () => {};
type Shown = { title: string; count: number }[];
vi.mock("@/components/tabs/UnsavedDialog", async (original) => ({
  ...(await original<object>()),
  // As the dialog does it: `saved` once nothing is left, otherwise the user's answer.
  chooseUnsaved: (_action: string, tabs: Shown, watch?: (show: (now: Shown | null) => void) => () => void) =>
    new Promise((resolve) => {
      const list = (t: Shown) => t.map((x) => `${x.title}:${x.count}`);
      opened.push(list(tabs));
      let stop = () => {};
      answer = (c) => (stop(), resolve(c));
      stop =
        watch?.((now) => {
          shown.push(now ? list(now) : null);
          if (!now) answer("saved");
        }) ?? stop;
    }),
}));

vi.stubGlobal("window", globalThis);
const tick = () => new Promise((r) => setTimeout(r, 20));
const stores = async () => ({
  tabs: (await import("./tabs")).useTabs,
  conns: (await import("./connections")).useConnections,
});
/** The commands that read the table. */
const reads = () => calls.filter((c) => c === "fetch_page" || c === "count_rows" || c === "table_meta");
const saves = () => calls.filter((c) => c === "table_save").length;
/** Whether the promise has settled, without waiting for it. */
const settled = async (p: Promise<unknown>) => Promise.race([p.then(() => true), new Promise((r) => setTimeout(() => r(false), 20))]);

beforeEach(async () => {
  const { tabs, conns } = await stores();
  gate = null;
  fail = false;
  for (const l of [calls, opened, shown]) l.length = 0;
  tabs.setState({ tabs: [], activeId: null });
  conns.setState({ configs: [], places: {}, status: {}, tables: {}, schemas: {}, databases: {}, expanded: {} });
  await conns.getState().reloadConfigs();
  conns.setState({ status: { c1: { state: "connected" } } });
});

const DELETE = { updates: {}, inserts: [], deletes: { '["5"]': [{ column: "id", value: "5" }] } } as never;
async function tableTab(name = "t") {
  const { tabs } = await stores();
  tabs.getState().openTable("c1", { database: "d", schema: "public", name });
  await tick();
  return tabs.getState().tabs.find((t) => t.title === name)!.id;
}
const tabOf = async (id: string) => (await stores()).tabs.getState().tabs.find((t) => t.id === id) as never as Record<string, unknown>;

describe("a table tab being saved", () => {
  it("reads nothing: no page, sort, filter, refresh or page size", async () => {
    const { tabs } = await stores();
    const id = await tableTab();
    tabs.getState().editTable(id, () => DELETE);
    const g = hold();
    const saving = tabs.getState().saveEdits(id);
    await tick();
    expect(await tabOf(id)).toMatchObject({ saving: true });
    calls.length = 0;
    await tabs.getState().loadPage(id, { page: 1 });
    await tabs.getState().loadPage(id, { pageSize: 100 });
    await tabs.getState().setSort(id, { column: "id", descending: true });
    await tabs.getState().setFilter(id, "id > 1");
    await tabs.getState().refreshTable(id);
    await tick();
    expect(reads()).toEqual([]);
    // Nothing was asked either: the save is under way.
    expect(opened).toEqual([]);
    expect(await tabOf(id)).toMatchObject({ page: 0, pageSize: 500, sort: null, filter: "" });
    g.open();
    expect(await saving).toBe(true);
    // Afterwards they work as before.
    await tabs.getState().loadPage(id, { page: 1 });
    expect(reads()).toEqual(["fetch_page"]);
    expect(await tabOf(id)).toMatchObject({ page: 1 });
  });

  it("is reloaded after an import or test data once the save is over, not before", async () => {
    const { tabs } = await stores();
    const id = await tableTab();
    tabs.getState().editTable(id, () => DELETE);
    const g = hold();
    const saving = tabs.getState().saveEdits(id);
    await tick();
    calls.length = 0;
    const reload = tabs.getState().reloadAfterChange(id);
    expect(await settled(reload)).toBe(false);
    expect(reads()).toEqual([]);
    g.open();
    expect(await saving).toBe(true);
    await reload;
    await tick();
    // Saved: reloaded as 刷新 does it (structure, page, count), nothing asked.
    expect(reads()).toEqual(["table_meta", "fetch_page", "count_rows"]);
    expect(opened).toEqual([]);
  });

  it("keeps the changes of a save that failed: only the page is read again, nothing asked", async () => {
    const { tabs } = await stores();
    const id = await tableTab();
    tabs.getState().editTable(id, () => DELETE);
    const g = hold();
    fail = true;
    const saving = tabs.getState().saveEdits(id);
    await tick();
    calls.length = 0;
    const reload = tabs.getState().reloadAfterChange(id);
    g.open();
    expect(await saving).toBe(false);
    await reload;
    expect(reads()).toEqual(["fetch_page"]);
    expect(opened).toEqual([]);
    expect(await tabOf(id)).toMatchObject({ edits: DELETE });
  });
});

describe("the question about unsaved changes asked while a save is under way", () => {
  it("goes away by itself once the save is done, and the action goes on", async () => {
    const { tabs } = await stores();
    const id = await tableTab();
    tabs.getState().editTable(id, () => DELETE);
    const g = hold();
    const saving = tabs.getState().saveEdits(id);
    await tick();
    const going = tabs.getState().resolveUnsaved((t) => t.id === id, "关闭标签页");
    await tick();
    expect(opened).toEqual([["t:1"]]);
    g.open();
    expect(await saving).toBe(true);
    expect(await going).toBe(true);
    expect(shown).toEqual([null]);
    expect(saves()).toBe(1);
  });

  it("stays when that save failed; 放弃 then works as before", async () => {
    const { tabs } = await stores();
    const id = await tableTab();
    tabs.getState().editTable(id, () => DELETE);
    const g = hold();
    fail = true;
    const saving = tabs.getState().saveEdits(id);
    await tick();
    const going = tabs.getState().resolveUnsaved((t) => t.id === id, "退出");
    g.open();
    expect(await saving).toBe(false);
    expect(await settled(going)).toBe(false);
    expect(shown).toEqual([]);
    answer("discard");
    expect(await going).toBe(true);
    expect(await tabOf(id)).toMatchObject({ edits: { deletes: {} } });
  });

  it("follows the counts: a tab whose save ended leaves the list, the others stay asked about", async () => {
    const { tabs } = await stores();
    const a = await tableTab("t");
    const b = await tableTab("u");
    tabs.getState().editTable(a, () => DELETE);
    tabs.getState().editTable(b, () => DELETE);
    const g = hold();
    const saving = tabs.getState().saveEdits(a);
    await tick();
    const going = tabs.getState().resolveUnsaved(() => true, "退出");
    await tick();
    expect(opened).toEqual([["t:1", "u:1"]]);
    g.open();
    expect(await saving).toBe(true);
    await tick();
    expect(shown).toEqual([["u:1"]]);
    expect(await settled(going)).toBe(false);
    answer("save");
    expect(await going).toBe(true);
    expect(saves()).toBe(2);
    expect(await tabOf(b)).toMatchObject({ edits: { deletes: {} } });
  });

  it("保存 pressed while that save is still on waits for it instead of failing or saving twice", async () => {
    const { tabs } = await stores();
    const id = await tableTab();
    tabs.getState().editTable(id, () => DELETE);
    const g = hold();
    const saving = tabs.getState().saveEdits(id);
    await tick();
    const going = tabs.getState().resolveUnsaved((t) => t.id === id, "断开连接");
    await tick();
    // The answer comes before the save is over (the dialog goes on watching until then).
    const watching = shown.length;
    answer("save");
    expect(await settled(going)).toBe(false);
    g.open();
    expect(await saving).toBe(true);
    expect(await going).toBe(true);
    expect(saves()).toBe(1);
    expect(shown.length).toBe(watching);
  });
});
