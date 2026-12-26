// @vitest-environment node
// A statement of a SQL file whose backup needs a decision (what it changes
// can't be told) asks with a way to decide: run it without a backup, or stop. Other failures
// keep stop / skip all / skip.
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, describe, expect, it, vi } from "vitest";

import type { BackupPlan } from "@/lib/backup";
import type { Question } from "@/lib/transfer";
import { formatBytes } from "@/lib/utils";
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
  return { ...ui, DialogContent: ({ children, className }: { children: ReactNode; className?: string }) => <Content className={className}>{children}</Content> };
});

// The button the window focuses (it is given the window's focus ref) is marked `data-focus`.
vi.mock("@/components/ui/button", async (original) => {
  const ui = await original<typeof import("@/components/ui/button")>();
  const { createElement, forwardRef } = await import("react");
  const Button = forwardRef<HTMLButtonElement, import("@/components/ui/button").ButtonProps>((props, ref) => createElement(ui.Button, { ...props, ref, ...(ref ? { "data-focus": "" } : {}) }));
  return { ...ui, Button };
});

const question = (extra: Partial<Question> = {}): Question => ({
  jobId: "j",
  statement: 1,
  line: 1,
  sql: "/*!50000 DELETE /* which? */ FROM q */",
  error: { kind: "query", message: "x", code: "BACKUP_DECISION" },
  ...extra,
});

async function render(q: Question): Promise<string> {
  const { useTransfers } = await import("@/stores/transfers");
  const { SqlErrorQuestion } = await import("./TransferPanel");
  useTransfers.setState({ questions: [q] });
  return renderToStaticMarkup(<SqlErrorQuestion />);
}

/** The opening tag of the first element with `attr`, and its classes. */
const tagWith = (html: string, attr: string) => new RegExp(`<[a-z0-9]+[^>]*${attr}[^>]*>`).exec(html)?.[0] ?? "";
const classesOf = (tag: string) => (/class="([^"]*)"/.exec(tag)?.[1] ?? "").split(" ");
const esc = (t: string) => t.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/'/g, "&#x27;").replace(/"/g, "&quot;");
const buttonWith = (html: string, label: string) => new RegExp(`<button[^>]*>${label}</button>`).exec(html)?.[0] ?? "";

afterAll(() => setDict("zh", zh));

describe("a SQL file statement waiting for a backup decision", () => {
  it.each(["zh", "en"] as const)("%s: offers to run it without a backup, as the main button, next to stop", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const html = await render(question({ withoutBackup: true }));
    const run = buttonWith(html, esc(tr("transfer.runWithoutBackup")));
    expect(run).not.toBe("");
    expect(run).toContain("bg-primary");
    expect(run).toContain(`title="${esc(tr("transfer.runWithoutBackupHint"))}"`);
    expect(buttonWith(html, esc(tr("transfer.abort")))).not.toBe("");
    // Skip is still there, no longer the main button.
    expect(buttonWith(html, esc(tr("tabs.skipContinue")))).not.toContain("bg-primary");
    // 1.17.0: it hasn't failed, it waits for a choice; the title says so.
    const at = { statement: "34", line: "60" };
    const html34 = await render(question({ withoutBackup: true, statement: 34, line: 60 }));
    expect(html34).toContain(esc(tr("transfer.statementNeedsDecisionLine", at)));
    expect(html34).not.toContain(esc(tr("transfer.statementFailedLine", at)));
    // The backup failed: the statement didn't run, the title doesn't call it failed either.
    const failed = await render(question({ statement: 34, line: 60, error: { kind: "query", message: "x", code: "BACKUP_FAILED" } }));
    expect(failed).toContain(esc(tr("transfer.statementNeedsDecisionLine", at)));
    expect(failed).not.toContain(esc(tr("transfer.statementFailedLine", at)));
  });

  // Until 2.0.0 it only said a decision was needed; the query tab's confirmation said why.
  // Every reason the backup can need a decision for is said, as there.
  it.each(["zh", "en"] as const)("%s: says why the backup needs a decision, as a query tab does", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const plan = (extra: Partial<BackupPlan>): BackupPlan => ({
      enabled: true,
      mode: "unknown",
      op: null,
      tables: [],
      notes: [],
      why: null,
      totalBytes: null,
      limitBytes: 200 * 1024 * 1024,
      tooBig: false,
      sizeUnknown: false,
      rowsAvailable: false,
      needsDecision: true,
      ...extra,
    });
    const cases: [BackupPlan, string[]][] = [
      [plan({ why: { why: "function", name: "walk_tax" } }), [tr("backup.unknownMessage"), tr("backup.whyFunction", { name: "walk_tax" })]],
      [plan({ why: { why: "program", keyword: "call" } }), [tr("backup.unknownMessage"), tr("backup.whyProgram", { keyword: "call" })]],
      [plan({ why: { why: "view", name: "v" } }), [tr("backup.whyView", { name: "v" })]],
      [plan({ why: { why: "unreadable" } }), [tr("backup.whyUnreadable")]],
      [plan({ why: { why: "transaction", keyword: "commit" } }), [tr("backup.whyTransaction", { keyword: "commit" })]],
      [plan({ why: { why: "dependents", what: "type" } }), [tr("backup.whyDependents", { what: "type" })]],
      [plan({ why: { why: "rowsHidden", table: "public.x" } }), [tr("backup.whyRowsHidden", { table: "public.x" }), tr("backup.hintRowsHidden")]],
      [plan({ why: { why: "moreRows", backed: 2, changed: 3 } }), [tr("backup.whyMoreRows", { backed: 2, changed: 3 }), tr("backup.hintMoreRows")]],
      [plan({ mode: "rows", tooBig: true, overWhileReading: true }), [tr("backup.overWhileReading", { limit: formatBytes(200 * 1024 * 1024) }), tr("backup.limitHint")]],
      [plan({ mode: "rows", tooBig: true, totalBytes: 300 * 1024 * 1024 }), [tr("backup.rowsTooBigMessage", { size: formatBytes(300 * 1024 * 1024), limit: formatBytes(200 * 1024 * 1024) })]],
      [plan({ mode: "tables", sizeUnknown: true }), [tr("backup.sizeUnknownMessage")]],
      [plan({ mode: "tables", sizeUnknown: true, sizeCause: "55P03" }), [tr("backup.busySizeMessage"), tr("backup.busyHint")]],
      // MariaDB: what it is, not "a view"; how to keep a copy.
      [plan({ why: { why: "versioned", table: "vt" } }), [tr("backup.whyVersioned", { table: "vt" }), tr("backup.hintVersioned")]],
      [plan({ why: { why: "sequence", name: "s1" } }), [tr("backup.whySequence", { name: "s1" }), tr("backup.hintSequence")]],
      // PostgreSQL: another database dropped whole, not "can't tell which tables".
      [plan({ why: { why: "dropDatabase", name: "b" } }), [tr("backup.whyDropDatabase", { name: "b" }), tr("backup.hintDropDatabase")]],
      // MariaDB DELETE HISTORY: the history, which no backup holds; the current rows stay.
      [plan({ why: { why: "history", table: "h" } }), [tr("backup.whyHistory", { table: "h" }), tr("backup.hintHistory")]],
      // A block of statements (MariaDB's BEGIN NOT ATOMIC), asked like CALL.
      [plan({ why: { why: "program", keyword: "begin not atomic" } }), [tr("backup.unknownMessage"), tr("backup.whyProgram", { keyword: "begin not atomic" })]],
    ];
    for (const [backupPlan, said] of cases) {
      const html = await render(question({ withoutBackup: true, error: { kind: "query", message: "x", code: "BACKUP_DECISION", data: { backupPlan } } }));
      for (const t of said) expect(html, JSON.stringify(backupPlan)).toContain(esc(t));
    }
    // A failure isn't a backup question: nothing more is said.
    const html = await render(question({ error: { kind: "query", message: "no such table", code: "1146 (42S02)" } }));
    expect(html).not.toContain(esc(tr("backup.unknownMessage")));
  });

  // MariaDB: a dropped database's system-versioned tables and sequences can't be backed up. The
  // question names them; "Run Anyway (Other Tables Backed Up)" still backs up the other tables,
  // and Skip is the main button.
  it.each(["zh", "en"] as const)("%s: a dropped database's objects no backup holds: named, run anyway or skip", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const backupPlan: BackupPlan = {
      enabled: true,
      mode: "tables",
      op: "query",
      tables: [{ schema: null, name: "plain", bytes: 16384, rows: 2, structureOnly: false, cascade: false }],
      notes: [],
      why: null,
      totalBytes: 16384,
      limitBytes: 200 * 1024 * 1024,
      tooBig: false,
      sizeUnknown: false,
      rowsAvailable: false,
      needsDecision: false,
      notBackedUp: [
        { what: "systemVersioned", names: ["shop.vt", "shop.vx"] },
        { what: "sequence", names: ["shop.s1"] },
      ],
    };
    const html = await render(question({ sql: "DROP DATABASE shop", withoutBackup: true, error: { kind: "query", message: "x", code: "BACKUP_DECISION", data: { backupPlan } } }));
    const sep = tr("common.listSep");
    const what = [tr("backup.lostVersioned", { names: `shop.vt${sep}shop.vx` }), tr("backup.lostSequences", { names: "shop.s1" })].join(tr("backup.lostSep"));
    expect(html).toContain(esc(tr("backup.lostOnDrop", { what })));
    expect(html).toContain(esc(tr("backup.hintLost")));
    // (Its label has brackets.)
    const run = buttonWith(html, esc(tr("transfer.runRestBackedUp")).replace(/[()]/g, "\\$&"));
    expect(run).toContain(`title="${esc(tr("transfer.runRestBackedUpHint"))}"`);
    expect(run).not.toContain("bg-primary");
    expect(html).not.toContain(esc(tr("transfer.runWithoutBackup")));
    expect(buttonWith(html, esc(tr("tabs.skipContinue")))).toContain("bg-primary");
  });

  // PostgreSQL DROP DATABASE of another database used to have "Run Without Backup" as the main
  // button, focused: Return dropped the whole database. Where what is lost can be named, Skip is
  // the main button and has the focus (as the MariaDB dropped database's question); where only
  // the tables can't be told (CALL, DO, a statement it can't read), as before.
  it.each(["zh", "en"] as const)("%s: Skip is the main, focused button wherever what is lost can be named", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const plan = (extra: Partial<BackupPlan>): BackupPlan => ({
      enabled: true, mode: "unknown", op: null, tables: [], notes: [], why: null, totalBytes: null, limitBytes: 200 * 1024 * 1024,
      tooBig: false, sizeUnknown: false, rowsAvailable: false, needsDecision: true, ...extra,
    });
    const named: BackupPlan[] = [
      plan({ why: { why: "dropDatabase", name: "b" } }),
      plan({ why: { why: "history", table: "h" } }),
      plan({ why: { why: "versioned", table: "vt" } }),
      plan({ why: { why: "sequence", name: "s1" } }),
      plan({ why: { why: "cascadeHidden", table: "public.c" } }),
      plan({ why: { why: "rowsHidden", table: "public.x" } }),
      plan({ why: { why: "otherDatabase", table: "visits", database: "crm", linked: true } }),
      plan({ why: { why: "moreRows", backed: 2, changed: 3 } }),
      plan({ mode: "tables", needsDecision: false, tables: [{ schema: null, name: "plain", bytes: 1, rows: 1, structureOnly: false, cascade: false }], notBackedUp: [{ what: "sequence", names: ["s1"] }] }),
    ];
    const untold: BackupPlan[] = [
      plan({ why: { why: "program", keyword: "call" } }),
      plan({ why: { why: "program", keyword: "do" } }),
      plan({ why: { why: "unreadable" } }),
      plan({ why: { why: "function", name: "walk_tax" } }),
      plan({ why: { why: "view", name: "v" } }),
      plan({ why: { why: "transaction", keyword: "commit" } }),
      plan({ why: { why: "dependents", what: "type" } }),
      plan({}),
    ];
    const skip = esc(tr("tabs.skipContinue"));
    const noBackup = (p: BackupPlan) => (p.notBackedUp ? esc(tr("transfer.runRestBackedUp")).replace(/[()]/g, "\\$&") : esc(tr("transfer.runWithoutBackup")));
    const ask = (backupPlan: BackupPlan) => render(question({ sql: "DROP DATABASE b", withoutBackup: true, error: { kind: "query", message: "x", code: "BACKUP_DECISION", data: { backupPlan } } }));
    for (const p of named) {
      const html = await ask(p);
      const label = JSON.stringify(p.why ?? p.notBackedUp);
      expect(buttonWith(html, skip), label).toContain("bg-primary");
      expect(buttonWith(html, skip), label).toContain("data-focus");
      expect(buttonWith(html, noBackup(p)), label).not.toBe("");
      expect(buttonWith(html, noBackup(p)), label).not.toContain("bg-primary");
      expect(buttonWith(html, noBackup(p)), label).not.toContain("data-focus");
      expect(html.match(/data-focus/g), label).toHaveLength(1);
    }
    for (const p of untold) {
      const html = await ask(p);
      const label = JSON.stringify(p.why);
      expect(buttonWith(html, noBackup(p)), label).toContain("bg-primary");
      expect(buttonWith(html, noBackup(p)), label).toContain("data-focus");
      expect(buttonWith(html, skip), label).not.toContain("bg-primary");
      expect(buttonWith(html, skip), label).not.toContain("data-focus");
      expect(html.match(/data-focus/g), label).toHaveLength(1);
    }
  });

  // Four buttons beside "Statements already run aren't undone" ran out of the window's left side
  // (in English most): the sentence is on a line of its own above them, and they wrap.
  it.each(["zh", "en"] as const)("%s: the sentence above the buttons, which wrap", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const backupPlan = { enabled: true, mode: "unknown", op: null, tables: [], notes: [], why: { why: "dropDatabase", name: "b" }, totalBytes: null, limitBytes: 1, tooBig: false, sizeUnknown: false, rowsAvailable: false, needsDecision: true } as BackupPlan;
    for (const q of [question({ withoutBackup: true, error: { kind: "query", message: "x", code: "BACKUP_DECISION", data: { backupPlan } } }), question({ alsoBackUp: ["a"], error: { kind: "query", message: "x", code: "BACKUP_NOT_COVERED" } }), question({ error: { kind: "query", message: "no such table", code: "1146 (42S02)" } })]) {
      const html = await render(q);
      const footer = /<div class="([^"]*)" data-testid="sql-question-footer">([\s\S]*)$/.exec(html)!;
      expect(footer[1]).toContain("flex-col");
      expect(footer[1]).toContain("items-stretch");
      expect(footer[1]).not.toContain("items-center");
      // First the sentence, on its own (not pushed aside by mr-auto), then a row of buttons that wraps.
      expect(footer[2]).toMatch(new RegExp(`^<span class="text-\\[11\\.5px\\] text-muted-foreground">${esc(tr("transfer.statementsAlready"))}</span><div class="[^"]*flex-wrap[^"]*"><button`));
      expect(footer[2]).not.toContain("mr-auto");
    }
    // The description: long names without spaces wrap.
    const html = await render(question({ withoutBackup: true, error: { kind: "query", message: "x".repeat(200), code: "BACKUP_DECISION", data: { backupPlan } } }));
    expect(html).toMatch(/<p[^>]*class="[^"]*\[overflow-wrap:anywhere\][^"]*"[^>]*>x{200}/);
  });

  // "Back up … too and retry" named every table on the button: at most three there, all of them
  // in the sentence above.
  it.each(["zh", "en"] as const)("%s: back up too names the first three tables on its button", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const tables = Array.from({ length: 8 }, (_, i) => `public.table_${i + 1}`);
    const message = tr("backup.notCoveredMessage", { tables: tables.join(tr("common.listSep")) });
    const html = await render(question({ alsoBackUp: tables, error: { kind: "query", message, code: "BACKUP_NOT_COVERED" } }));
    const sep = tr("common.listSep");
    const label = tr("transfer.backUpAlso", { tables: tr("backup.andMore", { list: tables.slice(0, 3).join(sep), count: 8 }) });
    const button = new RegExp(`<button[^>]*><span class="truncate">${esc(label).replace(/[()]/g, "\\$&")}</span></button>`).exec(html)?.[0] ?? "";
    expect(button).toContain("bg-primary");
    expect(button).toContain("data-focus");
    expect(button).not.toContain("table_4");
    // Every table in the description.
    expect(html).toContain(esc(message));
    for (const t of tables) expect(html).toContain(t);
    // Three or fewer: all on the button.
    const three = await render(question({ alsoBackUp: tables.slice(0, 3), error: { kind: "query", message: "x", code: "BACKUP_NOT_COVERED" } }));
    expect(three).toContain(`<span class="truncate">${esc(tr("transfer.backUpAlso", { tables: tables.slice(0, 3).join(sep) }))}</span>`);
  });

  // Two SQL files asking at once: answering the first kept the window open with the focus on the
  // button just pressed, where the second question may have its dangerous one ("Run It Anyway
  // (the Other Tables Still Backed Up)"), so a second Return ran it. Each question has buttons of
  // its own, and its main button takes the focus as it appears; a question without one leaves
  // none focused, as when the window opens.
  it("the next question in the queue has its own main button focused", async () => {
    setDict("zh", zh);
    const { useTransfers } = await import("@/stores/transfers");
    const { SqlErrorQuestion, questionKey } = await import("./TransferPanel");
    const first = question({ jobId: "a", withoutBackup: true });
    const second = question({ jobId: "b", error: { kind: "query", message: "no such table", code: "1146 (42S02)" } });
    useTransfers.setState({ questions: [first, second] });
    let html = renderToStaticMarkup(<SqlErrorQuestion />);
    expect(buttonWith(html, esc(tr("transfer.runWithoutBackup")))).toContain("autofocus");
    expect(html.match(/autofocus/g)).toHaveLength(1);
    // The first answered: the second's main button, Skip, takes the focus.
    useTransfers.setState({ questions: [second] });
    html = renderToStaticMarkup(<SqlErrorQuestion />);
    expect(buttonWith(html, esc(tr("tabs.skipContinue")))).toContain("autofocus");
    expect(html.match(/autofocus/g)).toHaveLength(1);
    expect(questionKey(second)).not.toBe(questionKey(first));
    expect(questionKey(first)).toBe(questionKey(first));
    // Next, one without a main button (too big, and the rows alone can't do): none focused.
    const big = question({ jobId: "c", backup: { table: "t", bytes: 10, limitBytes: 1, rowsOk: false } });
    useTransfers.setState({ questions: [second, big] });
    renderToStaticMarkup(<SqlErrorQuestion />);
    useTransfers.setState({ questions: [big] });
    html = renderToStaticMarkup(<SqlErrorQuestion />);
    expect(html).not.toContain("autofocus");
    expect(html).not.toContain("data-focus");
    expect(questionKey(big)).not.toBe(questionKey(second));
  });

  // The heights themselves are measured in a browser at the smallest window; here, what keeps them.
  it("never taller than the window: the explanation scrolls, the title, the statement and the buttons stay", async () => {
    setDict("en", en as never);
    const backupPlan: BackupPlan = {
      enabled: true, mode: "tables", op: null, tables: [{ schema: null, name: "plain", bytes: 1, rows: 1, structureOnly: false, cascade: false }], notes: [], why: null, totalBytes: 1,
      limitBytes: 200 * 1024 * 1024, tooBig: false, sizeUnknown: false, rowsAvailable: true, needsDecision: false, notBackedUp: [{ what: "sequence", names: ["s1", "s2"] }],
    };
    const lost = question({ withoutBackup: true, error: { kind: "query", message: "x", code: "BACKUP_DECISION", data: { backupPlan } } });
    const big = question({ backup: { table: "t", bytes: 10, limitBytes: 1, rowsOk: true } });
    for (const q of [lost, big]) {
      const html = await render(q);
      expect(classesOf(tagWith(html, 'role="dialog"'))).toEqual(expect.arrayContaining(["flex", "flex-col", "max-h-[calc(100vh-24px)]"]));
      expect(classesOf(tagWith(html, 'class="[^"]*pt-4'))).toContain("min-h-0");
      expect(classesOf(tagWith(html, 'data-testid="sql-question-text"'))).toEqual(expect.arrayContaining(["min-h-0", "overflow-y-auto"]));
      expect(classesOf(/<h2[^>]*>/.exec(html)?.[0] ?? "")).toContain("shrink-0");
      expect(classesOf(/<pre[^>]*>/.exec(html)?.[0] ?? "")).toContain("shrink-0");
      expect(classesOf(tagWith(html, 'class="[^"]*border-t'))).toContain("shrink-0");
    }
    setDict("zh", zh);
  });

  it("any other failure: stop, skip all, skip, as before", async () => {
    setDict("zh", zh);
    const html = await render(question({ error: { kind: "query", message: "no such table", code: "1146 (42S02)" } }));
    expect(html).not.toContain(esc(tr("transfer.runWithoutBackup")));
    expect(buttonWith(html, esc(tr("tabs.skipContinue")))).toContain("bg-primary");
    expect(html).toContain(esc(tr("transfer.statementFailedLine", { statement: "1", line: "1" })));
  });
});
