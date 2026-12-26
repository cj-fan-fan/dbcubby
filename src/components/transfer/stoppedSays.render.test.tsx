// @vitest-environment node
// A SQL file stopped half way through a statement that had dropped a table already (MariaDB's
// CREATE OR REPLACE TABLE … AS SELECT): under "Stopped…" the panel says what the stop has to say,
// that the old table may be gone and where its backup is, and what the backups did by then.
// Before, only "Stopped" was shown. A stop with nothing to say shows only that, and a stopped
// job isn't drawn as failed.
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, describe, expect, it, vi } from "vitest";

import type { DbError } from "@/lib/types";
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

async function render(error: DbError | null): Promise<string> {
  const { useTransfers } = await import("@/stores/transfers");
  const { TransferPanel } = await import("./TransferPanel");
  useTransfers.setState({
    jobs: [
      {
        id: "j",
        kind: "sqlFile",
        title: "t",
        connName: "c",
        path: "",
        startedAt: 0,
        progress: null,
        done: { jobId: "j", ok: false, cancelled: true, summary: null, error },
        startError: null,
        cancelling: false,
      },
    ],
  });
  return renderToStaticMarkup(<TransferPanel />);
}

const esc = (t: string) => t.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/'/g, "&#x27;").replace(/"/g, "&quot;");

afterAll(() => setDict("zh", zh));

describe("a SQL file stopped", () => {
  it.each(["zh", "en"] as const)("%s: the old table may be gone, said under Stopped", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const hint = lang === "zh" ? "原来的表可能已经没了。改之前的备份留着，在备份页里，可以用它恢复。" : "The old table may be gone. The backup from before the change is kept on the Backups page.";
    const note = lang === "zh" ? "备份了 heads.sql 改之前的 shop.t" : "Backed up shop.t before heads.sql changed it";
    const html = await render({ kind: "query", message: tr("transfer.stopped", { cancelNote: "" }), code: "CANCELLED", hint, data: { notes: [note] } });
    expect(html).toContain(esc(tr("transfer.stopped", { cancelNote: tr("transfer.statementsAlreadyRunArentUndone") })));
    expect(html).toContain(esc(hint));
    expect(html).toContain(esc(note));
    expect(html).toContain(esc(hint) + "</span>");
    expect(html.indexOf(esc(tr("transfer.statementsAlreadyRunArentUndone")))).toBeLessThan(html.indexOf(esc(hint)));
    expect(html).not.toContain("text-destructive");
  });

  it("nothing to say: only Stopped, as before", async () => {
    setDict("zh", zh);
    const html = await render(null);
    expect(html).toContain(esc(tr("transfer.stopped", { cancelNote: tr("transfer.statementsAlreadyRunArentUndone") })));
    expect(html).not.toContain("text-destructive");
  });
});
