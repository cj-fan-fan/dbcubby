import { afterEach, describe, expect, it } from "vitest";
import { markDraft } from "@/lib/localDrafts";
import { type Tab, useTabs } from "@/stores/tabs";
import { type DialogFinder, switchBlockers } from "./switchGuard";

// 1.10.0: a language switch re-mounts the UI, so it waits while anything unfinished
// exists — every kind of tab with unsaved changes, every local draft, every open dialog.
const tab = (t: Record<string, unknown>) => t as unknown as Tab;
const noDialogs: DialogFinder = { querySelectorAll: () => [] };

afterEach(() => useTabs.setState({ tabs: [] }));

describe("switch guard", () => {
  it("lets the switch go when nothing is unfinished", () => {
    useTabs.setState({ tabs: [tab({ kind: "query", title: "Q", resultEdits: [] }), tab({ kind: "users", title: "U", unsaved: 0 })] });
    expect(switchBlockers(noDialogs)).toEqual([]);
  });

  it.each(["users", "design", "collection", "mongo"])("stops it for unsaved changes in a %s tab", (kind) => {
    useTabs.setState({ tabs: [tab({ kind, title: `${kind} tab`, unsaved: 2 })] });
    expect(switchBlockers(noDialogs)).toEqual([`标签页「${kind} tab」`]);
  });

  it("stops it for grid edits in a table tab", () => {
    const edits = { inserts: [], deletes: {}, updates: { r1: { set: { name: "x" } } } };
    useTabs.setState({ tabs: [tab({ kind: "table", title: "orders", edits })] });
    expect(switchBlockers(noDialogs)).toEqual(["标签页「orders」"]);
  });

  it("stops it for local drafts (notes, a Redis value, a comparison…)", () => {
    markDraft("d1", "orders 的说明");
    markDraft("d2", "标签页「数据对比」");
    expect(switchBlockers(noDialogs)).toEqual(["orders 的说明", "标签页「数据对比」"]);
    markDraft("d1", null);
    markDraft("d2", null);
    expect(switchBlockers(noDialogs)).toEqual([]);
  });

  it("stops it while a dialog is open, but not for Settings itself", () => {
    const el = (title: string | null, ok: boolean) => ({
      closest: (s: string) => (ok && s === "[data-switch-ok]" ? {} : null),
      getAttribute: (n: string) => (n === "aria-label" ? title : null),
    });
    const doc: DialogFinder = { querySelectorAll: () => [el("Settings", true), el("New Connection", false), el(null, false)] };
    expect(switchBlockers(doc)).toEqual(["对话框「New Connection」", "打开的对话框"]);
  });
});
