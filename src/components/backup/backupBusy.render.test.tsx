// @vitest-environment node
// 1.15.0: when the automatic backup before a change fails because the table is
// busy (a lock, a lock timeout, a timeout — MySQL 1205 from the FOR UPDATE read, PostgreSQL's
// statistics waiting on ACCESS EXCLUSIVE), the question says so in plain words, the main button
// is 「再试一次」, 「不备份，继续」 stays but is not the red main button, and the server's own words
// are under 详细信息, not inside the sentence. A real disk / limit cause keeps the old wording.
// The dialog doesn't read the interface mode, so both modes get the same.
import type { ReactNode } from "react";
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

vi.mock("@/components/ui/dialog", async (original) => {
  const ui = await original<typeof import("@/components/ui/dialog")>();
  const { Content } = await import("@radix-ui/react-dialog");
  return { ...ui, DialogContent: ({ children }: { children: ReactNode }) => <Content>{children}</Content> };
});

const plan = (extra: Record<string, unknown> = {}) => ({
  enabled: true,
  mode: "tables",
  op: "update",
  tables: [{ schema: null, name: "r115_order", bytes: null, structureOnly: false, cascade: false }],
  notes: [],
  why: null,
  totalBytes: null,
  limitBytes: 200 * 1024 * 1024,
  tooBig: false,
  sizeUnknown: false,
  rowsAvailable: false,
  needsDecision: false,
  ...extra,
});

const failed = (cause: string, causeCode: string | null): DbError => ({
  kind: "query",
  message: `x: ${cause}`,
  code: "BACKUP_FAILED",
  data: { backupPlan: plan(), cause, causeCode },
});

async function render(error: DbError): Promise<string> {
  const { useBackupAsk } = await import("@/stores/backupAsk");
  const { default: BackupDecision } = await import("./BackupDecision");
  useBackupAsk.setState({ current: { error, resolve: () => {} } });
  return renderToStaticMarkup(<BackupDecision />);
}

const button = (html: string, testid: string) => new RegExp(`<button[^>]*data-testid="${testid}"[^>]*>`).exec(html)?.[0] ?? "";
const description = (html: string) => /<p[^>]*id="radix-[^"]*"[^>]*>([\s\S]*?)<\/p>/.exec(html)?.[1] ?? "";

afterAll(() => setDict("zh", zh));

const esc = (t: string) => t.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/'/g, "&#x27;").replace(/"/g, "&quot;");

describe("the backup failed because the table is busy", () => {
  it.each(["zh", "en"] as const)("%s: MySQL 1205, PostgreSQL 55P03, a timeout: wait and try again", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    for (const [cause, code] of [
      ["Lock wait timeout exceeded; try restarting transaction", "1205 (HY000)"],
      ["canceling statement due to lock timeout", "55P03"],
      ["database is locked", "SQLITE_BUSY"],
    ] as const) {
      const html = await render(failed(cause, code));
      expect(html, code).toContain(esc(tr("backup.busyFailedMessage")));
      expect(html, code).toContain(esc(tr("backup.busyHint")));
      expect(html, code).not.toContain(esc(tr("backup.failedHint"))); // nothing about disk space
      // The server's words: under 详细信息 (screen readers still read them), not in the sentence.
      expect(description(html), code).not.toContain(cause);
      expect(html, code).toMatch(new RegExp(`data-testid="backup-raw" class="sr-only">\\[${code.replace(/[()]/g, "\\$&")}\\] ${cause}<`));
      // 再试一次 is the main button; 不备份，继续 is still there, not red.
      const retry = button(html, "backup-retry");
      expect(retry, code).toContain("bg-primary");
      expect(html, code).toContain(`>${tr("backup.retry")}<`);
      const skip = button(html, "backup-skip");
      expect(skip, code).not.toBe("");
      expect(skip, code).not.toContain("bg-destructive");
      expect(html.indexOf('data-testid="backup-skip"'), code).toBeLessThan(html.indexOf('data-testid="backup-retry"'));
    }
  });

  it("PostgreSQL: the size couldn't be estimated because the statistics waited on a lock", async () => {
    setDict("zh", zh);
    const html = await render({ kind: "query", message: "x", code: "BACKUP_DECISION", data: { backupPlan: plan({ sizeUnknown: true, needsDecision: true, sizeCause: "TIMEOUT" }) } });
    expect(html).toContain(esc(tr("backup.busySizeMessage")));
    // Our own time limit, so no server words: said in words, not "TIMEOUT".
    expect(html).toContain(esc(tr("backup.sizeTimeoutRaw")));
    expect(html).not.toContain(">TIMEOUT<");
    expect(html).not.toContain(esc(tr("backup.sizeUnknownMessage")));
    expect(button(html, "backup-retry")).toContain("bg-primary");
    expect(button(html, "backup-skip")).not.toContain("bg-destructive");
    // Statistics simply missing (no cause): as before.
    const plain = await render({ kind: "query", message: "x", code: "BACKUP_DECISION", data: { backupPlan: plan({ sizeUnknown: true, needsDecision: true }) } });
    expect(plain).toContain(esc(tr("backup.sizeUnknownMessage")));
    expect(plain).not.toContain('data-testid="backup-retry"');
  });

  it.each(["zh", "en"] as const)("%s: a real disk problem keeps the old wording and buttons", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const html = await render(failed("No space left on device (os error 28)", null));
    expect(html).toContain(esc(tr("backup.failedMessagePlain")));
    expect(html).toContain(esc(tr("backup.failedHint")));
    expect(html).not.toContain('data-testid="backup-retry"');
    expect(button(html, "backup-skip")).toContain("bg-destructive");
    expect(description(html)).not.toContain("No space left"); // the raw words under 详细信息 here too
    expect(html).toContain("No space left on device (os error 28)");
  });
});

describe("the transaction failed while the backup was planned", () => {
  it.each(["zh", "en"] as const)("%s: says to roll back first, offers it, and nothing that can't work", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const aborted: DbError[] = [
      { kind: "query", message: "x", code: "BACKUP_DECISION", data: { txAborted: true, backupPlan: plan({ sizeUnknown: true, needsDecision: true, sizeCause: "55P03" }) } },
      { ...failed("current transaction is aborted", "25P02"), data: { txAborted: true, backupPlan: plan(), cause: "current transaction is aborted", causeCode: "25P02" } },
    ];
    for (const e of aborted) {
      const html = await render(e);
      expect(html).toContain(esc(tr("backup.txAbortedMessage")));
      expect(button(html, "backup-rollback")).toContain("bg-primary");
      expect(button(html, "backup-skip")).toBe("");
      expect(button(html, "backup-retry")).toBe("");
      expect(html).not.toContain(esc(tr("backup.sizeUnknownMessage")));
    }
  });
  it("回滚 doesn't run the change; the error carries the transaction and the wish to roll back", async () => {
    setDict("zh", zh);
    const { backed } = await import("@/lib/api");
    const { useBackupAsk } = await import("@/stores/backupAsk");
    useBackupAsk.setState({ current: null });
    let n = 0;
    const tx = { status: "failed", statements: 1, startedAt: 1, lost: false };
    const run = backed(async () => {
      n++;
      throw { kind: "query", message: "x", code: "BACKUP_FAILED", data: { txAborted: true, backupPlan: plan(), cause: "c", causeCode: "25P02", tx } };
    }).catch((e: DbError) => e);
    for (let i = 0; i < 50 && !useBackupAsk.getState().current; i++) await new Promise((r) => setTimeout(r, 0));
    useBackupAsk.getState().current!.resolve("rollback");
    const e = (await run) as DbError;
    expect(n).toBe(1);
    expect(e).toMatchObject({ code: "BACKUP_NOT_RUN", data: { tx, rollback: true } });
    const fs = await import("node:fs");
    const path = await import("node:path");
    expect(fs.readFileSync(path.join(__dirname, "../../stores/tabs.ts"), "utf8")).toContain("if (err.data?.rollback === true) void get().endTx(id, false);");
  });
});

describe("再试一次 runs the change again as planned and may ask again", () => {
  it("retry is never sent to the backend; a second failure asks again", async () => {
    const { backed } = await import("@/lib/api");
    const { useBackupAsk } = await import("@/stores/backupAsk");
    useBackupAsk.setState({ current: null }); // left by the renders above
    const sent: (string | null)[] = [];
    let n = 0;
    const run = backed(async (choice) => {
      sent.push(choice);
      n++;
      if (n <= 2) throw failed("Lock wait timeout exceeded", "1205 (HY000)");
      return "done";
    });
    const answer = async (c: "retry" | "skip") => {
      for (let i = 0; i < 50 && !useBackupAsk.getState().current; i++) await new Promise((r) => setTimeout(r, 0));
      const cur = useBackupAsk.getState().current;
      if (!cur) throw new Error(`not asked; sent so far ${JSON.stringify(sent)}`);
      useBackupAsk.setState({ current: null });
      cur!.resolve(c);
    };
    await answer("retry");
    await answer("retry");
    await expect(run).resolves.toBe("done");
    expect(sent).toEqual([null, null, null]);
  });

  it("as long as it stays locked it asks again, never the raw error", async () => {
    const { backed } = await import("@/lib/api");
    const { useBackupAsk } = await import("@/stores/backupAsk");
    useBackupAsk.setState({ current: null });
    const sent: (string | null)[] = [];
    const run = backed(async (choice) => {
      sent.push(choice);
      if (sent.length <= 9) throw failed("Lock wait timeout exceeded", "1205 (HY000)");
      return "done";
    });
    for (let k = 0; k < 9; k++) {
      for (let i = 0; i < 50 && !useBackupAsk.getState().current; i++) await new Promise((r) => setTimeout(r, 0));
      const cur = useBackupAsk.getState().current;
      if (!cur) throw new Error(`not asked the ${k + 1}th time`);
      useBackupAsk.setState({ current: null });
      cur.resolve("retry");
    }
    await expect(run).resolves.toBe("done");
    expect(sent).toHaveLength(10);
  });

  it("只备份要改的行 and then locked: asked again, the choice kept", async () => {
    const { backed } = await import("@/lib/api");
    const { useBackupAsk } = await import("@/stores/backupAsk");
    useBackupAsk.setState({ current: null });
    const sent: (string | null)[] = [];
    const run = backed(async (choice) => {
      sent.push(choice);
      if (sent.length === 1) throw { kind: "query", message: "x", code: "BACKUP_DECISION", data: { backupPlan: plan({ tooBig: true, needsDecision: true, rowsAvailable: true }) } };
      if (sent.length === 2) throw failed("Lock wait timeout exceeded", "1205 (HY000)");
      return "done";
    });
    for (const c of ["rowsOnly", "retry"] as const) {
      for (let i = 0; i < 50 && !useBackupAsk.getState().current; i++) await new Promise((r) => setTimeout(r, 0));
      const cur = useBackupAsk.getState().current!;
      useBackupAsk.setState({ current: null });
      cur.resolve(c);
    }
    await expect(run).resolves.toBe("done");
    expect(sent).toEqual([null, "rowsOnly", "rowsOnly"]);
  });
});

describe("the question names what is missing", () => {
  const ask = (extra: Record<string, unknown>): DbError => ({ kind: "query", message: "x", code: "BACKUP_DECISION", data: { backupPlan: plan({ needsDecision: true, ...extra }) } });
  it.each(["zh", "en"] as const)("%s", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const why = async (w: Record<string, unknown>) => render(ask({ mode: "unknown", tables: [], why: w, databases: [{ name: "shop", current: true }, { name: "crm", current: false }] }));
    let html = await why({ why: "otherDatabase", table: "visits", database: "crm", linked: true });
    expect(html).toContain(esc(tr("backup.whyOtherDatabaseLinked", { table: "visits", database: "crm" })));
    expect(html).toContain(esc(tr("backup.hintOtherDatabase", { first: tr("backup.currentDatabase", { name: "shop" }), others: "crm" })));
    expect(html).not.toContain(esc(tr("backup.unknownMessage")));
    expect(button(html, "backup-retry")).toBe("");
    html = await why({ why: "cascadeHidden", table: "visits" });
    expect(html).toContain(esc(tr("backup.hintCascadeHidden")));
    expect(html).not.toContain(esc(tr("backup.unknownMessage")));
    // Rows that turned up in between: trying again is the main way out.
    html = await why({ why: "moreRows", backed: 2, changed: 3 });
    expect(button(html, "backup-retry")).not.toBe("");
    expect(button(html, "backup-skip")).not.toBe("");
    // Over the limit found while reading: no size that is under the limit.
    html = await render(ask({ mode: "rows", tooBig: true, overWhileReading: true, rowsAvailable: true }));
    expect(html).toContain(esc(tr("backup.overWhileReading", { limit: "200.0 MB" })));
    // The backup failed one of our own checks: that, not disk space.
    html = await render(failed("rows are missing", "BACKUP_FEWER_ROWS"));
    expect(html).not.toContain(esc(tr("backup.failedHint")));
  });
});
