// @vitest-environment node
// 大白话 (1.15.0): in simple mode the original error is never lost. Under
// 「详细信息」 it has the code, message, detail, hint, position (and PostgreSQL's CONTEXT);
// collapsed, it is still in the page for screen readers (visually hidden, no focusable buttons);
// and 「复制原始错误」 copies the server's own words with the position.
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

import type { DbError } from "@/lib/types";
import { useConnections } from "@/stores/connections";
import { useNovice } from "@/stores/novice";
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

// A real PostgreSQL error (from src/lib/plain/__fixtures__/live-postgres.json's shape).
const error: DbError & { cancelled?: boolean } = {
  kind: "query",
  code: "23503",
  message: 'insert or update on table "n115_orders" violates foreign key constraint "n115_orders_customer_id_fkey"',
  detail: 'Key (customer_id)=(999) is not present in table "n115_customers".',
  hint: "n115 a hint <with> & marks",
  position: 42,
  data: { context: "SQL statement \"n115 context\"" },
};

const esc = (s: string) => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");

beforeAll(() => {
  useConnections.setState({ configs: [{ id: "n115_c", name: "n115_c", kind: "postgres", environment: "test" } as never], loaded: true });
  useNovice.setState({ mode: "simple", loaded: true });
});
afterAll(() => {
  setDict("zh", zh);
  useNovice.setState({ mode: "full" });
});

describe("详细信息 keeps the whole original error", () => {
  it.each(["zh", "en"] as const)("%s: expanded, collapsed (screen readers) and copied", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const { ErrorPanel, PlainDetails } = await import("@/components/tabs/ErrorPanel");
    const { rawText } = await import("@/components/novice/PlainError");
    const fields = [error.code!, error.message, error.detail!, error.hint!, "n115 context", tr("plain.position", { n: 42 })];

    const expanded = renderToStaticMarkup(<PlainDetails id="d" error={error} open location={{ line: 1, col: 42 }} onLocate={() => {}} />);
    for (const f of fields) expect(expanded, f).toContain(esc(f));
    expect(expanded).not.toContain("sr-only");
    expect(expanded).toContain("<button"); // 去第 1 行第 42 列

    const collapsed = renderToStaticMarkup(<PlainDetails id="d" error={error} open={false} location={{ line: 1, col: 42 }} onLocate={() => {}} />);
    expect(collapsed).toContain('class="sr-only"');
    for (const f of fields) expect(collapsed, f).toContain(esc(f));
    expect(collapsed).not.toContain("<button");

    // The panel in simple mode: explanation first, the original collapsed but present and linked.
    const panel = renderToStaticMarkup(<ErrorPanel error={error} connId="n115_c" />);
    expect(panel).toContain('data-testid="plain-box"');
    const id = /aria-controls="([^"]+)"/.exec(panel)?.[1];
    expect(id).toBeTruthy();
    expect(panel).toContain(`id="${id}"`);
    expect(panel).toContain('aria-expanded="false"');
    expect(panel).toContain(tr("plain.copyDetails"));
    for (const f of fields) expect(panel, f).toContain(esc(f));

    // Copied: the server's words as they came, not translated, with the position.
    expect(rawText(error)).toBe(
      [
        `[23503] ${error.message}`,
        `DETAIL: ${error.detail}`,
        `HINT: ${error.hint}`,
        "POSITION: 42",
        'CONTEXT: SQL statement "n115 context"',
      ].join("\n"),
    );
  });

  it.each(["zh", "en"] as const)("%s: the save error banner keeps it too", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const { useTabs } = await import("@/stores/tabs");
    useTabs.setState({ tabs: [{ id: "n115_t", kind: "table", connId: "n115_c", edits: { updates: {}, inserts: [], deletes: {} }, undo: [], redo: [] }], activeId: "n115_t" } as never);
    const { SaveErrorBanner } = await import("@/components/tabs/EditActions");
    const html = renderToStaticMarkup(<SaveErrorBanner err={{ ...error, inTx: false, row: null }} onDismiss={() => {}} />);
    expect(html).toContain('data-testid="plain-banner"');
    const raw = /<span id="([^"]+)" data-testid="plain-banner-raw" class="sr-only">/.exec(html);
    expect(raw).toBeTruthy();
    expect(html).toContain(`aria-controls="${raw?.[1]}"`);
    for (const f of [error.code!, error.message, error.detail!, error.hint!, tr("plain.position", { n: 42 })]) expect(html, f).toContain(esc(f));
    expect(html).toContain(tr("plain.copyDetails"));
  });

  it("copies just the message when that is all there is", async () => {
    const { rawText } = await import("@/components/novice/PlainError");
    expect(rawText({ kind: "query", message: "n115 only" })).toBe("n115 only");
    expect(rawText({ kind: "query", message: "m", position: 0 } as DbError)).toBe("m\nPOSITION: 0");
  });
});
