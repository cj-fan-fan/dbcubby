// @vitest-environment node
// MariaDB `DROP DATABASE` of a database holding system-versioned tables or sequences, which no
// backup holds yet: the backend refuses to run it until the user says so. The question names
// them; its buttons are only Cancel (focused first) and "Run Anyway (Other Tables Backed Up)",
// never "run without a backup" at this step. The question about the size that may follow is the
// same as ever.
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, describe, expect, it, vi } from "vitest";

import type { DbError } from "@/lib/types";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict, tr } from "@/i18n";
import { formatBytes } from "@/lib/utils";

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

vi.mock("@/components/ui/dialog", async (original) => {
  const ui = await original<typeof import("@/components/ui/dialog")>();
  const { Content } = await import("@radix-ui/react-dialog");
  return { ...ui, DialogContent: ({ children }: { children: ReactNode }) => <Content>{children}</Content> };
});

const plan = (extra: Record<string, unknown> = {}) => ({
  enabled: true,
  mode: "tables",
  op: "query",
  tables: [{ schema: null, name: "plain", bytes: 16384, structureOnly: false, cascade: false }],
  notes: [],
  why: null,
  totalBytes: 16384,
  limitBytes: 200 * 1024 * 1024,
  tooBig: false,
  sizeUnknown: false,
  rowsAvailable: false,
  needsDecision: false,
  ...extra,
});

const decision = (extra: Record<string, unknown>): DbError => ({ kind: "query", message: "x", code: "BACKUP_DECISION", data: { backupPlan: plan(extra) } });
const lost = [{ what: "systemVersioned", names: ["shop.vt"] }, { what: "sequence", names: ["shop.s1"] }];

async function render(error: DbError): Promise<string> {
  const { useBackupAsk } = await import("@/stores/backupAsk");
  const { default: BackupDecision } = await import("./BackupDecision");
  useBackupAsk.setState({ current: { error, resolve: () => {} } });
  return renderToStaticMarkup(<BackupDecision />);
}

const buttons = (html: string) => [...html.matchAll(/<button[^>]*>([\s\S]*?)<\/button>/g)].map((m) => m[1].replace(/<[^>]+>/g, ""));
const esc = (t: string) => t.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/'/g, "&#x27;").replace(/"/g, "&quot;");

afterAll(() => setDict("zh", zh));

describe("a dropped database holding what no backup holds", () => {
  it.each(["zh", "en"] as const)("%s: names them; Cancel or run anyway, nothing else", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    // Over the limit as well: still only this question first.
    for (const extra of [{ notBackedUp: lost }, { notBackedUp: lost, tooBig: true, needsDecision: true, totalBytes: 300 * 1024 * 1024 }]) {
      const html = await render(decision(extra));
      const what = [tr("backup.lostVersioned", { names: "shop.vt" }), tr("backup.lostSequences", { names: "shop.s1" })].join(tr("backup.lostSep"));
      expect(html).toContain(esc(tr("backup.lostOnDrop", { what })));
      expect(html).toContain(esc(tr("backup.hintLost")));
      expect(buttons(html)).toEqual([tr("tabs.cancel"), tr("backup.runAnywayLost")]);
      expect(html).toContain('data-testid="backup-accept-lost"');
      expect(html).not.toContain(esc(tr("backup.skipAndRun")));
      expect(html).not.toContain(esc(tr("backup.skipWarning")));
      expect(html).not.toContain(esc(tr("backup.tooBigMessage", { size: formatBytes(300 * 1024 * 1024), limit: formatBytes(200 * 1024 * 1024) })));
    }
  });
  it("the size question after it is as before: no backup, or cancel", async () => {
    setDict("zh", zh);
    const html = await render(decision({ tooBig: true, needsDecision: true, totalBytes: 300 * 1024 * 1024 }));
    expect(buttons(html)).toEqual([tr("tabs.cancel"), tr("backup.skipAndRun")]);
    expect(html).toContain(esc(tr("backup.tooBigMessage", { size: formatBytes(300 * 1024 * 1024), limit: formatBytes(200 * 1024 * 1024) })));
    expect(html).not.toContain(esc(tr("backup.hintLost")));
  });
  it("switched off (no backup planned): not this question", async () => {
    setDict("zh", zh);
    const html = await render(decision({ enabled: false, notBackedUp: lost, mode: "none" }));
    expect(buttons(html)).not.toContain(tr("backup.runAnywayLost"));
  });
});

// Forty long names without spaces ran out of the window's right side, and "Back up … and retry"
// named every table on its button. The sentences wrap wherever they must; the button names the
// first three, the sentence above all of them.
describe("long names in the backup questions", () => {
  const long = Array.from({ length: 8 }, (_, i) => `shop.table_${i + 1}_with_a_very_long_name_that_keeps_going_on_and_on`);
  it.each(["zh", "en"] as const)("%s: the sentences wrap; the button names three", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const html = await render(decision({ notBackedUp: [{ what: "sequence", names: long }] }));
    // The description and the hint under it.
    expect(html).toMatch(/<p[^>]*class="[^"]*\[overflow-wrap:anywhere\][^"]*"[^>]*>[^<]*shop\.table_1_with/);
    expect(html).toMatch(new RegExp(`<div class="[^"]*\\[overflow-wrap:anywhere\\][^"]*">${esc(tr("backup.hintLost")).slice(0, 10)}`));

    const sep = tr("common.listSep");
    const error: DbError = { kind: "query", message: "x", code: "BACKUP_NOT_COVERED", data: { tables: long } };
    const covered = await render(error);
    expect(covered).toMatch(/<p[^>]*class="[^"]*\[overflow-wrap:anywhere\][^"]*"/);
    // Every name in the sentence.
    expect(covered).toContain(esc(tr("backup.notCoveredMessage", { tables: long.join(sep) })));
    const label = tr("backup.coverAndRetry", { tables: tr("backup.andMore", { list: long.slice(0, 3).join(sep), count: 8 }) });
    const button = /<button[^>]*data-testid="backup-cover"[^>]*>([\s\S]*?)<\/button>/.exec(covered)!;
    expect(button[1]).toBe(`<span class="truncate">${esc(label)}</span>`);
    expect(button[0]).toContain("min-w-0");
    expect(button[0]).not.toContain("table_4");
    // Three or fewer: all on the button.
    const three = await render({ ...error, data: { tables: long.slice(0, 3) } });
    expect(three).toContain(`<span class="truncate">${esc(tr("backup.coverAndRetry", { tables: long.slice(0, 3).join(sep) }))}</span>`);
  });

  it("a confirmation's backup lines wrap too (the query tab's and the AI tool's approval window)", async () => {
    const { BackupLines } = await import("@/components/ui/confirm");
    const html = renderToStaticMarkup(<BackupLines lines={[{ text: long.join(","), tone: "warn" }]} />);
    expect(html).toContain(`<span class="min-w-0 [overflow-wrap:anywhere]">${long.join(",")}</span>`);
  });
});
