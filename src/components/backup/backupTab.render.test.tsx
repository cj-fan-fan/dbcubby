// 1.15.1: the restore button stays in sight, the chosen backup survives a language switch (which
// draws the view anew), and MongoDB counts 份, not 条.
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";

import zh from "@/i18n/zh";
import type { BackupTab } from "@/stores/tabs";

const chosen: unknown[] = [];
vi.mock("react", async (original) => {
  const react = await original<typeof import("react")>();
  // The first state of the view is what a new mount starts from.
  return { ...react, useState: (init: unknown) => (chosen.push(typeof init === "function" ? "" : init), react.useState(init)) };
});

it("a view drawn anew starts with the backup the tab remembers", async () => {
  const { default: BackupTabView } = await import("./BackupTabView");
  const tab = { id: "t", kind: "backup", connId: "c", title: "", sessionId: null, error: null, table: null, focus: { entryId: "chosen-one", table: null }, focusNonce: 0, busy: false, status: null } as unknown as BackupTab;
  renderToStaticMarkup(<BackupTabView tab={tab} active />);
  expect(chosen).toContain("chosen-one");
});

it("the restore button is stuck to the bottom, its problem above it and not pushing it out", async () => {
  const { RestoreBar } = await import("./PreviewPane");
  const html = renderToStaticMarkup(<RestoreBar problem={"long ".repeat(200)}><button>go</button></RestoreBar>);
  expect(html).toMatch(/^<div class="[^"]*sticky bottom-0[^"]*bg-background/);
  expect(html).toMatch(/max-h-28 overflow-y-auto"><div role="alert"/);
  expect(html.indexOf("long")).toBeLessThan(html.indexOf("<button>go"));
  expect(renderToStaticMarkup(<RestoreBar problem={null}>x</RestoreBar>)).not.toContain("alert");
});

it("MongoDB documents are counted in 份", () => {
  const m = zh.mongo as Record<string, string>;
  for (const k of ["docRange", "documentsPerPage", "nPage", "total", "totalOf", "loadedLoadMore", "countInParens", "readRemainingDocumentsChartThem"]) {
    expect(m[k], k).toContain("份");
    expect(m[k], k).not.toContain("条");
  }
});

it("exporting a backup doesn't say it changes data", async () => {
  const { exportConfirm } = await import("./BackupTabView");
  const { confirmSummary } = await import("@/components/ui/confirm");
  for (const auth of [false, true]) {
    const o = exportConfirm(auth);
    expect(o.summary).toBeNull();
    expect(confirmSummary(o)).toBeNull();
    expect(o.message.includes("\n\n")).toBe(auth);
  }
});

// 1.18.0 (the 1.17.0 release report, 3): in a window 900 wide the Source text (144 px at least) lay
// over the Content column, and the orange lines under it were a word or two a line in English.
it("a backup's source keeps to its column, its notes have the whole width", async () => {
  const { BackupRow } = await import("./BackupTabView");
  const entry = {
    id: "e", createdMs: 0, size: 10, connId: "c", source: { type: "statement", op: "update", targets: ["customers"] }, outcome: "uncertain", damaged: "short",
    tables: [{ table: { name: "customers" }, relation: { leftOut: [{ why: "foreignTable", tables: ["remote_orders"] }] } }],
  } as never;
  const html = renderToStaticMarkup(<table><BackupRow entry={entry} selected={false} onPick={() => {}} onExport={() => {}} onDelete={() => {}} /></table>);
  expect(html).not.toMatch(/min-w-/);
  const rows = html.split("<tr").slice(1);
  expect(rows).toHaveLength(2);
  expect(rows[1]).toMatch(/^[^>]*><td colSpan="5"/i);
  // In the first row only what was backed up and when: no note.
  expect(rows[0]).not.toContain("text-warning");
  expect(rows[1]).toContain("text-warning");
  // A narrow list has what is in it under its source, a wide one in a column of its own.
  expect(rows[0]).toMatch(/@\[28rem\]:hidden/);
  expect(rows[0]).toMatch(/hidden px-2 [^"]*@\[28rem\]:table-cell/);
});

// Two backups of the same name made the same minute (an import done twice, a restore tried again)
// show their seconds in the list, as the results and errors that name one do; one alone shows the
// minute, as before.
it("backups of the same name made the same minute show their seconds in the list; one alone doesn't", async () => {
  const { BackupRow } = await import("./BackupTabView");
  const { secondsShown } = await import("@/lib/backup");
  vi.useFakeTimers({ now: new Date(2026, 5, 1, 12, 30), toFake: ["Date"] });
  try {
    const at = (m: number, s: number) => new Date(2026, 5, 1, 12, m, s).getTime();
    const tables = [{ schema: null, name: "db12", rows: 1, structureOnly: false, partial: false }];
    const imp = (id: string, createdMs: number, op = "import") => ({ id, createdMs, size: 10, connId: "c", kind: "redis", source: { type: "beforeChange", op, targets: [], statement: null, client: null }, tables }) as never;
    const undo = (id: string, createdMs: number) => ({ id, createdMs, size: 10, connId: "c", kind: "redis", source: { type: "beforeRestore", restoreOf: "x", created: [] }, tables }) as never;
    // The same minute and name; another name that minute; the next minute; the minute before.
    const list = [imp("a", at(1, 5)), imp("b", at(1, 40)), imp("c", at(1, 50), "flushDb"), imp("d", at(2, 5)), imp("e", at(0, 59)), undo("f", at(3, 1)), undo("g", at(3, 2))];
    const shown = secondsShown(list);
    expect([...shown].sort()).toEqual(["a", "b", "f", "g"]);
    const time = (e: (typeof list)[number]) =>
      renderToStaticMarkup(<table><BackupRow entry={e} seconds={shown.has((e as { id: string }).id)} selected={false} onPick={() => {}} onExport={() => {}} onDelete={() => {}} /></table>).match(/tabular-nums">([^<]+)</)?.[1];
    expect(list.map(time)).toEqual(["12:01:05", "12:01:40", "12:01", "12:02", "12:00", "12:03:01", "12:03:02"]);
  } finally {
    vi.useRealTimers();
  }
});
