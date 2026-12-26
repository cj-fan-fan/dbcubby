// @vitest-environment node
// Restoring a backup, or undoing a restore, on a production connection asks for the database's
// name to be typed first. The line above the field says it once: "输入库名 shop 确认" / "Type the
// database name shop to confirm" (the label used to say "confirm" itself, so it came out twice).
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, describe, expect, it, vi } from "vitest";

import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import type { Entry, Outcome, Preview } from "@/lib/backup";

// The pane drawn in a given state: its states by the order they are made (`over` replaces some).
const st = vi.hoisted(() => ({ over: {} as Record<number, unknown>, calls: 0 }));
vi.mock("react", async (original) => {
  const react = await original<typeof import("react")>();
  const useState = (init: unknown) => {
    const i = st.calls++;
    return react.useState(i in st.over ? st.over[i] : init);
  };
  return { ...react, useState };
});
vi.mock("@/components/ui/button", () => ({
  Button: ({ children }: { children: ReactNode }) => <button>{children}</button>,
}));

const { PreviewPane } = await import("./PreviewPane");

// The pane's states, in the order it makes them.
const PREVIEW = 0;
const LOADING = 1;
const OUTCOME = 8;
const UNDO_PREVIEW = 15;
const UNDO_ASKED = 16;

const entry = { id: "e", connId: "c", kind: "mysql", createdMs: 0, size: 10, source: { type: "statement", op: "delete", targets: ["orders"] }, tables: [{ table: { name: "orders" } }] } as unknown as Entry;
const production = { entry, tables: [], atomic: true, lockSecs: 1, production: true, otherPlace: null, confirmName: "walk_maria", asNew: false, deleteNewRows: false } as Preview;
const restored: Outcome = { beforeId: "b", tables: [], elapsedMs: 5 };

function pane(over: Record<number, unknown>): string {
  st.over = over;
  st.calls = 0;
  return renderToStaticMarkup(<PreviewPane entry={entry} connId="c" focusTable={null} onError={() => {}} />);
}

/** The text of every line naming the database to type (the name is in a span of its own). */
function typedLines(html: string): string[] {
  return [...html.matchAll(/<label class="text-xs text-muted-foreground">([\s\S]*?)<\/label>/g)].map((m) => m[1].replace(/<[^>]+>/g, ""));
}

afterAll(() => setDict("zh", zh));

describe("the line above the database name to type", () => {
  it.each([
    ["zh", zh, "输入库名 walk_maria 确认"],
    ["en", en, "Type the database name walk_maria to confirm"],
  ] as const)("%s: says confirm once, for a restore and for an undo", (lang, dict, line) => {
    setDict(lang, dict as never);
    // Restoring.
    expect(typedLines(pane({ [PREVIEW]: production, [LOADING]: false }))).toEqual([line]);
    // Undoing that restore.
    expect(typedLines(pane({ [PREVIEW]: production, [LOADING]: false, [OUTCOME]: restored, [UNDO_PREVIEW]: production, [UNDO_ASKED]: true }))).toEqual([line]);
  });

  it("no such line where no name is asked for", () => {
    setDict("zh", zh);
    const plain = { ...production, production: false, confirmName: null };
    expect(typedLines(pane({ [PREVIEW]: plain, [LOADING]: false }))).toEqual([]);
    expect(typedLines(pane({ [PREVIEW]: plain, [LOADING]: false, [OUTCOME]: restored, [UNDO_PREVIEW]: plain, [UNDO_ASKED]: true }))).toEqual([]);
  });
});
