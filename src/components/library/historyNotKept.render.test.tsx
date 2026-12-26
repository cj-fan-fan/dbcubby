// @vitest-environment node
// 1.17.0: a query history entry whose statement held a password is stored as NOT_KEPT. The panel
// shows the UI's words for it, and nothing that would put a statement in an editor or keep it:
// no Insert / New Tab / Favorite in the preview, only Delete in the menu, and double-click or
// Enter inserts nothing. An entry kept as typed has them all.
import { renderToStaticMarkup } from "react-dom/server";
import { beforeAll, describe, expect, it, vi } from "vitest";

import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { NOT_KEPT } from "@/lib/notKept";
import type { HistoryEntry } from "@/lib/types";

vi.mock("@tauri-apps/api/event", () => ({ listen: () => Promise.resolve(() => {}) }));

const entry = (statement: string): HistoryEntry =>
  ({ id: 1, connId: "c1", connName: "v117", kind: "mysql", database: null, statement, executedAt: 0, elapsedMs: 1, rows: null, hasMore: false, affected: 1, ok: true, error: null, params: null, plan: null }) as never;

beforeAll(() => setDict("zh", zh));

describe("a history entry not kept (it held a password)", () => {
  it("shows the UI's words, no button that would insert, open or keep it, only Delete", async () => {
    const { HistoryActions, HistoryStatement, historyActions } = await import("./LibraryPanel");
    const gone = entry(NOT_KEPT);
    expect(historyActions(gone)).toEqual(["delete"]);
    expect(renderToStaticMarkup(<HistoryActions entry={gone} />)).toBe("");
    const line = renderToStaticMarkup(<HistoryStatement entry={gone} />);
    expect(line).toContain(zh.common.notKept);
    expect(line).not.toContain("font-mono");
    setDict("en", en);
    expect(renderToStaticMarkup(<HistoryStatement entry={gone} />)).toContain(en.common.notKept);
    setDict("zh", zh);
  });

  it("an entry kept as typed keeps every action 完", async () => {
    const { HistoryActions, HistoryStatement, historyActions } = await import("./LibraryPanel");
    const kept = entry("SELECT * FROM 客户 -- 😀");
    expect(historyActions(kept)).toEqual(["insert", "open", "copy", "favorite", "delete"]);
    const buttons = renderToStaticMarkup(<HistoryActions entry={kept} />);
    for (const label of [zh.library.insert, zh.library.newTab, zh.library.favoriteLabel]) expect(buttons).toContain(label);
    expect(renderToStaticMarkup(<HistoryStatement entry={kept} />)).toContain("SELECT * FROM 客户 -- 😀");
  });
});
