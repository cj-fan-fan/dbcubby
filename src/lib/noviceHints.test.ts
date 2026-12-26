// 新手界面 (1.15.0): commands that can't do anything yet say why (设计表 with no
// table selected, in the 更多 panel and with ⌥⌘T), and switching to simple mode with unsaved
// edits says they were kept.
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));
vi.mock("@/lib/api", () => ({ api: new Proxy({}, { get: () => () => Promise.resolve(null) }) }));

import { keepEditsOnSwitch, openDesigner } from "@/lib/commands";
import { NO_EDITS } from "@/lib/tableEdit";
import { useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import zh from "@/i18n/zh";
import { setDict, tr } from "@/i18n";

const conn = { id: "n115_c", name: "n115_c", kind: "postgres", environment: "test", host: "localhost", port: 5432, user: "u", database: "shop" };

beforeEach(() => {
  setDict("zh", zh);
  useUi.setState({ hint: null });
  useTabs.setState({ tabs: [], activeId: null } as never);
  useConnections.setState({ configs: [conn as never], selected: null, status: {} } as never);
});

describe("设计表 with nothing to design says what to do", () => {
  it("nothing selected, no tab", () => {
    openDesigner(false);
    expect(useUi.getState().hint?.text).toBe(tr("novice.pickTableFirst"));
    expect(useUi.getState().hint?.text).toContain("先在左边选一张表");
  });

  it("the connection itself selected (connected), no table", () => {
    useConnections.setState({ selected: `c\u001f${conn.id}`, status: { [conn.id]: { state: "connected" } } } as never);
    const open = vi.spyOn(useTabs.getState(), "openDesign");
    openDesigner(false);
    expect(open).not.toHaveBeenCalled();
    expect(useUi.getState().hint?.text).toBe(tr("novice.pickTableFirst"));
  });

  it("a table of a connection that isn't connected", () => {
    useConnections.setState({ selected: `t\u001f${conn.id}\u001fshop\u001fpublic\u001fn115_orders` } as never);
    openDesigner(false);
    expect(useUi.getState().hint?.text).toBe(tr("novice.connectFirst"));
  });

  it("a table selected and connected opens the designer, no hint", () => {
    useConnections.setState({ selected: `t\u001f${conn.id}\u001fshop\u001fpublic\u001fn115_orders`, status: { [conn.id]: { state: "connected" } } } as never);
    const openDesign = vi.fn();
    useTabs.setState({ openDesign } as never);
    openDesigner(false);
    expect(openDesign).toHaveBeenCalledWith(conn.id, { database: "shop", schema: "public", name: "n115_orders" }, false, undefined);
    expect(useUi.getState().hint).toBeNull();
  });
});

describe("switching to simple mode with unsaved edits says they were kept", () => {
  const table = (id: string, edits: unknown) => ({ id, kind: "table", connId: conn.id, edits, tx: null }) as never;
  const edited = { updates: { "1": { key: ["1"], set: { name: "x" } } }, inserts: [], deletes: {} };

  it("one table with edits, one without", () => {
    useTabs.setState({ tabs: [table("a", edited), table("b", NO_EDITS)] } as never);
    keepEditsOnSwitch("simple");
    expect(useUi.getState().hint?.text).toBe(tr("novice.switchKeptEdits", { n: 1 }));
    expect(useUi.getState().hint?.text).toContain("完成编辑");
  });

  it("nothing unsaved, or switching to full: no note", () => {
    useTabs.setState({ tabs: [table("b", NO_EDITS)] } as never);
    keepEditsOnSwitch("simple");
    expect(useUi.getState().hint).toBeNull();
    useTabs.setState({ tabs: [table("a", edited)] } as never);
    keepEditsOnSwitch("full");
    expect(useUi.getState().hint).toBeNull();
  });

  it("an open transaction counts too", () => {
    useTabs.setState({ tabs: [{ ...(table("t", NO_EDITS) as object), tx: { status: "active" } }] } as never);
    keepEditsOnSwitch("simple");
    expect(useUi.getState().hint?.text).toBe(tr("novice.switchKeptEdits", { n: 1 }));
  });
});
