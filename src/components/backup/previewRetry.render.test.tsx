// @vitest-environment node
// The restore preview couldn't be read (the database not reachable, or a dropped database not
// made again yet): the error has a "Try Again" next to it that reads the preview again, so the
// user doesn't have to restart the app once the cause is put right. While it reads, the usual
// "reading" line shows and the error is gone.
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, beforeEach, describe, expect, it, vi } from "vitest";

import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import type { Entry } from "@/lib/backup";

// The pane drawn in a given state: its states by the order they are made (`over` replaces some);
// every state change is recorded, and every button's click is kept by its test id.
const st = vi.hoisted(() => ({ over: {} as Record<number, unknown>, calls: 0, sets: [] as unknown[], clicks: {} as Record<string, () => void> }));
vi.mock("react", async (original) => {
  const react = await original<typeof import("react")>();
  const useState = (init: unknown) => {
    const i = st.calls++;
    const [v, set] = react.useState(i in st.over ? st.over[i] : init);
    return [v, (x: unknown) => (st.sets.push(x), set(x as never))];
  };
  return { ...react, useState };
});
vi.mock("@/components/ui/button", () => ({
  Button: ({ children, onClick, ...rest }: { children: ReactNode; onClick?: () => void; "data-testid"?: string }) => {
    if (rest["data-testid"] && onClick) st.clicks[rest["data-testid"]] = onClick;
    return <button data-testid={rest["data-testid"]}>{children}</button>;
  },
}));

const { PreviewPane, Problem } = await import("./PreviewPane");

// The pane's states, in the order it makes them.
const PREVIEW = 0;
const LOADING = 1;
const ERROR = 19;

const entry = { id: "e", connId: "c", kind: "postgres", createdMs: 0, size: 10, source: { type: "statement", op: "delete", targets: ["orders"] }, tables: [{ table: { name: "orders" } }] } as unknown as Entry;
function pane(over: Record<number, unknown>): string {
  st.over = over;
  st.calls = 0;
  st.clicks = {};
  return renderToStaticMarkup(<PreviewPane entry={entry} connId="c" focusTable={null} onError={() => {}} />);
}

beforeEach(() => {
  st.sets = [];
});
afterAll(() => setDict("zh", zh));

describe("a preview that couldn't be read", () => {
  it.each([
    ["zh", zh, "再试一次", "正在比较备份和现在的库…"],
    ["en", en, "Try Again", "Comparing the backup with the database now…"],
  ] as const)("has Try Again next to the error, which reads it again (%s)", (lang, dict, again, reading) => {
    setDict(lang, dict as never);
    const html = pane({ [PREVIEW]: null, [LOADING]: false, [ERROR]: "connection refused" });
    expect(html).toMatch(/<div role="alert"[^>]*>(?:(?!<\/div>)[\s\S])*connection refused(?:(?!<\/div>)[\s\S])*<button data-testid="preview-retry">([^<]*)<\/button>/);
    expect(html).toContain(`<button data-testid="preview-retry">${again}</button>`);
    // Clicked: the count of tries goes up, which reads the preview again.
    st.clicks["preview-retry"]();
    const step = st.sets.find((x) => typeof x === "function") as (n: number) => number;
    expect(step(0)).toBe(1);
    expect(step(4)).toBe(5);
    // Reading again: the error is cleared (as every read does) and the reading line shows.
    const readingHtml = pane({ [PREVIEW]: null, [LOADING]: true, [ERROR]: null });
    expect(readingHtml).not.toContain("preview-retry");
    expect(readingHtml).not.toContain('role="alert"');
    expect(readingHtml).toContain(reading);
  });

  it("other problems (a refused restore, an undo) have no such button: they read again on their own", () => {
    setDict("zh", zh);
    expect(renderToStaticMarkup(<Problem text="x" />)).not.toContain("<button");
    expect(renderToStaticMarkup(<Problem text="x" onRetry={() => {}} />)).toContain(">再试一次</button>");
    // A long name without spaces wraps instead of running out of the pane.
    expect(renderToStaticMarkup(<Problem text={"a".repeat(300)} />)).toContain('class="min-w-0 flex-1 [overflow-wrap:anywhere]"');
  });
});
