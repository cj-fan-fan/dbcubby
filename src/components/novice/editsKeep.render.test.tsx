// @vitest-environment node
// 新手界面 (1.15.0): switching to simple mode never takes away unsaved table edits,
// an open transaction or a half-written query. A table tab with edits (or a transaction open)
// stays editable — 保存 / 放弃 / 撤销, 提交 / 回滚 and an unlocked grid — through three switches.
import type { ReactElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

import { useConnections } from "@/stores/connections";
import { useNovice } from "@/stores/novice";
import type { QueryTab, TableTab } from "@/stores/tabs";
import { NO_EDITS, type Edits } from "@/lib/tableEdit";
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
  const fail = () => Promise.reject(new Error("n115 no backend"));
  const api = new Proxy(m.api, {
    get: (t, k) => {
      const v = (t as Record<string | symbol, unknown>)[k];
      return typeof v === "function" ? fail : v;
    },
  });
  return { ...m, api };
});

// The grids and the editor draw on a canvas / CodeMirror: stand-ins show what they were given.
vi.mock("@/components/grid/TableGrid", () => ({
  TableGrid: ({ locked }: { locked?: boolean }) => <div data-testid="grid" data-locked={String(!!locked)} />,
}));
vi.mock("@/components/editor/SqlEditor", async () => {
  const { forwardRef } = await import("react");
  return { SqlEditor: forwardRef(({ value }: { value: string }, _ref) => <textarea data-testid="sql" defaultValue={value} />) };
});

const conn = { id: "n115_c", name: "n115_c", kind: "postgres", environment: "test", host: "localhost", port: 5432, user: "u", database: "shop" };

const edits: Edits = {
  updates: { "1": { key: ["1"], set: { name: "n115 changed" } } as never },
  inserts: [{ id: "n1", values: {} } as never],
  deletes: {},
};

function tableTab(id: string, e: Edits, tx: TableTab["tx"]): TableTab {
  return {
    id,
    kind: "table",
    connId: conn.id,
    title: "n115_orders",
    table: { database: "shop", schema: "public", name: "n115_orders" },
    sort: null,
    filter: "",
    page: 0,
    pageSize: 100,
    loading: false,
    result: { columns: [{ name: "id" }, { name: "name" }], rows: [["1", "a"]] } as never,
    totalRows: 1,
    meta: { columns: [], key: { columns: ["id"] }, readOnly: null } as never,
    metaError: null,
    commitMode: tx ? "manual" : "auto",
    tx,
    txBusy: false,
    txNotice: null,
    edits: e,
    undo: [NO_EDITS],
    redo: [],
    saving: false,
    saveError: null,
    saved: null,
  } as unknown as TableTab;
}

const draft = "SELECT * FROM n115_orders WHERE name LIKE '%n115";
const queryTab = {
  id: "n115_q",
  kind: "query",
  connId: conn.id,
  title: "n115 query",
  database: "shop",
  sql: draft,
  commitMode: "auto",
  tx: null,
  txBusy: false,
  txNotice: null,
  pending: null,
  running: false,
  cancelling: false,
  loadingMore: false,
  results: [],
  activeResult: 0,
  lastRun: null,
  explain: null,
  showPlan: false,
  resultEdits: [],
} as unknown as QueryTab;

function setMode(mode: "simple" | "full") {
  // As the store does at once (the file and native menu follow over IPC, not here).
  useNovice.setState({ mode, loaded: true });
}

beforeAll(() => {
  useConnections.setState({ configs: [conn as never], loaded: true });
  const error = console.error;
  vi.spyOn(console, "error").mockImplementation((...args: unknown[]) => {
    if (typeof args[0] === "string" && args[0].includes("useLayoutEffect does nothing on the server")) return;
    error(...args);
  });
});
afterAll(() => {
  setDict("zh", zh);
  useNovice.setState({ mode: "full", editing: {} });
});

describe("switching modes keeps unsaved work (switched 3 times)", () => {
  it.each(["zh", "en"] as const)("%s: a table with edits, a table with an open transaction, a half-written query", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const { TableTabView } = await import("@/components/tabs/TableTabView");
    const { QueryTabView } = await import("@/components/tabs/QueryTabView");
    const withEdits = tableTab("n115_t1", edits, null);
    const withTx = tableTab("n115_t2", NO_EDITS, { status: "active", statements: 2, startedAt: 1, lost: false } as never);
    const clean = tableTab("n115_t3", NO_EDITS, null);
    const { useTabs } = await import("@/stores/tabs");
    useTabs.setState({ tabs: [withEdits, withTx, clean, queryTab], activeId: withEdits.id } as never);
    useNovice.setState({ editing: {} });

    const render = (el: ReactElement) => renderToStaticMarkup(el);
    const save = `>${tr("tabs.save")}<`;
    const discard = `>${tr("tabs.discard")}<`;
    const undoTitle = tr("tabs.undo", { undo_edit: "" }).trim().slice(0, 4);
    const commit = `>${tr("tabs.commit")}<`;
    const rollBack = `>${tr("tabs.rollBack")}<`;

    for (const mode of ["full", "simple", "full", "simple"] as const) {
      setMode(mode);
      const tabs = useTabs.getState().tabs as (TableTab | QueryTab)[];
      const t1 = tabs[0] as TableTab;
      const t2 = tabs[1] as TableTab;
      const t3 = tabs[2] as TableTab;
      const q = tabs[3] as QueryTab;
      // The edits themselves are untouched.
      expect(t1.edits, mode).toBe(edits);

      const a = render(<TableTabView tab={t1} />);
      expect(a, `edits in ${mode}`).toContain(save);
      expect(a, `edits in ${mode}`).toContain(discard);
      expect(a, `edits in ${mode}`).toContain(undoTitle);
      expect(a, `edits in ${mode}`).toMatch(/>2<!-- -->|>2</); // 2 changes
      expect(a, `edits in ${mode}`).toContain('data-locked="false"');
      expect(a, `edits in ${mode}`).not.toContain('data-testid="table-edit"');
      if (mode === "simple") {
        expect(a).toContain('data-testid="table-done"');
        // 完成编辑 and 保存 keep their text however narrow the row (it wraps instead).
        expect(a).toContain(`<span>${tr("novice.doneEditing")}</span>`);
        expect(a).toContain(`<span>${tr("tabs.save")}</span>`);
        expect(a).not.toMatch(new RegExp(`sr-only">${tr("tabs.save")}<`));
      } else {
        // The full interface gives way in steps as before.
        expect(a).toContain(`group-data-[tb3]/tb:sr-only">${tr("tabs.save")}<`);
      }

      const b = render(<TableTabView tab={t2} />);
      expect(b, `transaction in ${mode}`).toContain(commit);
      expect(b, `transaction in ${mode}`).toContain(rollBack);
      expect(b, `transaction in ${mode}`).toContain(save);
      expect(b, `transaction in ${mode}`).toContain('data-locked="false"');

      // Nothing unsaved: simple mode opens it read-only (the lock still works).
      const c = render(<TableTabView tab={t3} />);
      if (mode === "simple") {
        expect(c).toContain('data-testid="table-edit"');
        expect(c).not.toContain(save);
        expect(c).toContain('data-locked="true"');
        expect(c).toContain(`<span>${tr("novice.edit")}</span>`);
      } else {
        expect(c).toContain(save);
      }

      expect(q.sql).toBe(draft);
      const d = render(<QueryTabView tab={q} active />);
      expect(d, `query in ${mode}`).toContain(draft.replace(/'/g, "&#x27;"));
    }
  });
});

describe("saving after switching to simple mode", () => {
  it.each(["zh", "en"] as const)("%s: the tab stays editable and 「完成编辑」 is there once the edits are saved", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const { TableTabView } = await import("@/components/tabs/TableTabView");
    const { keepEditsOnSwitch } = await import("@/lib/commands");
    const { useTabs } = await import("@/stores/tabs");
    const t = tableTab("n115_s1", edits, null);
    const other = tableTab("n115_s2", NO_EDITS, null);
    useTabs.setState({ tabs: [t, other], activeId: t.id } as never);
    useNovice.setState({ editing: {} });

    setMode("simple");
    keepEditsOnSwitch("simple");
    // Marked at the switch: only the tab with edits.
    expect(useNovice.getState().editing).toEqual({ n115_s1: true });

    // Saved: no edits left (what a successful save leaves behind).
    const saved = { ...t, edits: NO_EDITS, undo: [NO_EDITS], saved: { at: 1 } } as unknown as TableTab;
    useTabs.setState({ tabs: [saved, other] } as never);
    const html = renderToStaticMarkup(<TableTabView tab={saved} />);
    expect(html).toContain('data-locked="false"');
    expect(html).toContain('data-testid="table-done"');
    expect(html).toContain(`<span>${tr("novice.doneEditing")}</span>`);
    expect(html).not.toContain('data-testid="table-edit"');
    // The tab that had nothing unsaved is still read-only.
    const plain = renderToStaticMarkup(<TableTabView tab={other} />);
    expect(plain).toContain('data-testid="table-edit"');
    expect(plain).toContain('data-locked="true"');
    useNovice.setState({ editing: {} });
  });
});
