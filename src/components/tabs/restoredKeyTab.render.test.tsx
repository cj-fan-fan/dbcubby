// @vitest-environment node
// 1.17.0: a Redis key tab comes back without its key name (names
// aren't kept). Selected at start it showed what it was and a button to its database's key list;
// clicked later it woke up, read the key "" and said "This key no longer exists". Now it shows the
// same however it is selected, and never opens the key view; other restored tabs are unchanged.
import { renderToStaticMarkup } from "react-dom/server";
import type { ReactElement, ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => null) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict, tr } from "@/i18n";
import type { SavedTab } from "@/lib/openTabs";
import { insertIntoTab } from "@/lib/commands";
import { nodeKey, useConnections } from "@/stores/connections";
import { showsDormant, type Tab, useTabs } from "@/stores/tabs";
import { runTransferCommand, useTransfers } from "@/stores/transfers";

import { DormantView } from "./RestoredTab";

const conn = (id: string, kind: string) => ({ id, name: id, kind, host: "", port: 0, user: "", database: "", environment: "dev" }) as never;

const SAVED: SavedTab[] = [
  { kind: "query", connId: "pg", titleKey: { key: "tabs.query", params: { queryCounter: 1 } }, dbKind: "postgres", database: "shop", commitMode: "auto", text: "SELECT 1", cursor: null, txOpen: false, from: null },
  { kind: "table", connId: "pg", title: "orders", database: "shop", schema: "public", name: "orders", view: "data", txOpen: false, from: null },
  { kind: "redisKey", connId: "rd", db: 3, from: null },
  { kind: "status", connId: "pg", titleKey: { key: "tabs.status", params: { name: "pg" } }, from: null },
  { kind: "redisConsole", connId: "rd", titleKey: { key: "tabs.console", params: { consoleCounter: 1 } }, dbKind: "redis", db: 3, text: "GET r117:k", from: null },
];

const calls = {
  connect: vi.fn(async () => true),
  expandConnection: vi.fn(async () => {}),
  expandDatabase: vi.fn(async () => {}),
  setSelected: vi.fn(),
};

const tab = (kind: string): Tab => useTabs.getState().tabs.find((t) => t.kind === kind)!;
const keyTab = () => tab("redisKey");
const select = (id: string) => useTabs.getState().setActive(id);

/** What the main area shows for the tab (App.tsx): DormantView, or the tab's own view. The Redis
 *  key view of a tab without its key reads the key "" and says it no longer exists (walk e9). */
function shown(t: Tab): string {
  if (showsDormant(t)) return renderToStaticMarkup(<DormantView tab={t} />);
  return t.kind === "redisKey" ? `NONE ${tr("redis.keyNoLongerExistsMay")}` : `<the ${t.kind} view>`;
}

function expectKeyNote(lang: "zh" | "en") {
  const html = shown(keyTab());
  expect(html).toContain(tr("tabs.dormantKey", { db: "db3" }));
  expect(html).toContain(tr("tabs.dormantKeyOpen", { db: "db3" }));
  expect(html).not.toContain(zh.redis.keyNoLongerExistsMay);
  expect(html).not.toContain(en.redis.keyNoLongerExistsMay);
  expect(html).not.toContain("NONE");
  if (lang === "zh") expect(html).toContain("上次这里开着 db3 里的一个键");
  else expect(html).toContain("A key of db3 was open here");
}

/** The button of the view, found in what DormantView returns (it uses no hooks). */
function button(el: ReactNode): ReactElement<{ onClick: () => void; children: ReactNode }> | null {
  if (!el || typeof el !== "object") return null;
  if (Array.isArray(el)) return el.map(button).find(Boolean) ?? null;
  const e = el as ReactElement<{ onClick?: () => void; children?: ReactNode }>;
  if (typeof e.props?.onClick === "function") return e as never;
  return button(e.props?.children);
}

describe("a restored Redis key tab without its key name", () => {
  beforeEach(() => {
    setDict("zh", zh);
    for (const f of Object.values(calls)) f.mockClear();
    useTabs.setState({ tabs: [], activeId: null });
    useTransfers.setState({ redisExportTarget: null } as never);
    useConnections.setState({ configs: [conn("pg", "postgres"), conn("rd", "redis")], selected: null, status: { rd: { state: "connected" } }, ...calls } as never);
  });

  it("clicked later, shows what it was, not that the key is gone (Chinese and English)", () => {
    useTabs.getState().restoreTabs(SAVED, 0, false);
    expect(useTabs.getState().activeId).toBe(tab("query").id);
    select(keyTab().id);
    expect(useTabs.getState().activeId).toBe(keyTab().id);
    expect(keyTab().dormant).toBe(true);
    expect(showsDormant(keyTab())).toBe(true);
    expectKeyNote("zh");
    setDict("en", en);
    expectKeyNote("en");
    // Nothing was opened or connected for it.
    expect(calls.connect).not.toHaveBeenCalled();
  });

  it("clicked again while selected, or reached by inserting into it, stays the same", () => {
    useTabs.getState().restoreTabs(SAVED, 0, false);
    select(keyTab().id);
    select(keyTab().id);
    expectKeyNote("zh");
    select(tab("query").id);
    insertIntoTab(keyTab().id, "x");
    expect(useTabs.getState().activeId).toBe(keyTab().id);
    expectKeyNote("zh");
  });

  it("selected because the tab next to it was closed, shows the same", async () => {
    useTabs.getState().restoreTabs(SAVED, 1, false);
    await useTabs.getState().closeTab(tab("table").id, { force: true });
    expect(useTabs.getState().activeId).toBe(keyTab().id);
    expectKeyNote("zh");
    setDict("en", en);
    expectKeyNote("en");
  });

  it("selected at start, shows the same as before, also when its tab is clicked", () => {
    useTabs.getState().restoreTabs(SAVED, 2, false);
    expect(useTabs.getState().activeId).toBe(keyTab().id);
    expectKeyNote("zh");
    select(keyTab().id);
    expectKeyNote("zh");
    expect(calls.connect).not.toHaveBeenCalled();
  });

  it("never shows the key view, even if something marked it opened", () => {
    useTabs.getState().restoreTabs(SAVED, 0, false);
    expect(showsDormant({ ...keyTab(), dormant: false } as Tab)).toBe(true);
    expect(showsDormant({ ...keyTab(), dormant: undefined } as Tab)).toBe(true);
  });

  it("its button selects that connection's database in the sidebar and closes the tab", async () => {
    useTabs.getState().restoreTabs(SAVED, 0, false);
    select(keyTab().id);
    const t = keyTab();
    const b = button(DormantView({ tab: t }));
    expect(renderToStaticMarkup(<>{b!.props.children}</>)).toBe(tr("tabs.dormantKeyOpen", { db: "db3" }));
    b!.props.onClick();
    await vi.waitFor(() => expect(useTabs.getState().tabs.some((x) => x.id === t.id)).toBe(false));
    expect(calls.expandConnection).toHaveBeenCalledWith("rd");
    expect(calls.expandDatabase).toHaveBeenCalledWith("rd", "db3");
    expect(calls.setSelected).toHaveBeenCalledWith(nodeKey.db("rd", "db3"));
  });

  it("opening a real key named \"\" opens that key, not the tab without a name", () => {
    useTabs.getState().restoreTabs(SAVED, 0, false);
    const restored = keyTab().id;
    useTabs.getState().openRedisKey("rd", 3, "");
    const keys = useTabs.getState().tabs.filter((t) => t.kind === "redisKey");
    expect(keys).toHaveLength(2);
    const opened = keys.find((t) => t.id !== restored)!;
    expect(useTabs.getState().activeId).toBe(opened.id);
    expect(opened.kind === "redisKey" && opened.keyNotKept).toBeFalsy();
    expect(showsDormant(opened)).toBe(false);
  });

  it("exporting from it exports its database, not a key named \"\"", () => {
    useTabs.getState().restoreTabs(SAVED, 2, false);
    runTransferCommand("export");
    expect(useTransfers.getState().redisExportTarget).toEqual({ connId: "rd", db: 3, keys: [], pattern: null });
  });

  it("other restored tabs: selected at start they wait for Open, clicked they open; editors show at once", () => {
    useTabs.getState().restoreTabs(SAVED, 3, false);
    const status = tab("status");
    expect(useTabs.getState().activeId).toBe(status.id);
    expect(shown(status)).toContain(tr("tabs.dormantTitle"));
    select(status.id);
    expect(shown(tab("status"))).toBe("<the status view>");
    expect(tab("query").dormant).toBe(true);
    expect(shown(tab("query"))).toBe("<the query view>");
    expect(shown(tab("redisConsole"))).toBe("<the redisConsole view>");
    expect(shown(tab("table"))).toContain(tr("tabs.dormantTitle"));
  });

  it("other restored tabs: opened again from the sidebar, ⌘K or 在库里查找, they open, as a click does", async () => {
    useTabs.getState().restoreTabs(SAVED, 0, false);
    // The status page from ⌘K / the sidebar.
    useTabs.getState().openStatus("pg");
    expect(useTabs.getState().activeId).toBe(tab("status").id);
    expect(shown(tab("status"))).toBe("<the status view>");
    // A table from 在库里查找: opened with the filter, not loaded behind "not opened yet".
    useTabs.getState().openTable("pg", { database: "shop", schema: "public", name: "orders" }, { filter: " id = 7 " });
    const t = tab("table");
    expect(useTabs.getState().activeId).toBe(t.id);
    expect(showsDormant(t)).toBe(false);
    expect(t.kind === "table" && [t.filter, t.loading]).toEqual(["id = 7", true]);
    expect(shown(t)).toBe("<the table view>");
    // Selected because the tab next to it closed: not asked for, so it still waits.
    useTabs.setState({ tabs: [], activeId: null });
    useTabs.getState().restoreTabs(SAVED, 0, false);
    await useTabs.getState().closeTab(tab("query").id, { force: true });
    expect(useTabs.getState().activeId).toBe(tab("table").id);
    expect(shown(tab("table"))).toContain(tr("tabs.dormantTitle"));
  });
});
