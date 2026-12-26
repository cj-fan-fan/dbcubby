// @vitest-environment node
// The approval window's last line says what an error after approval leaves behind, as the
// backend found it: a rollback only where that is known; tables without transactions, MySQL's
// DDL, MongoDB and Redis each said as they are; nothing promised where it wasn't checked, nor
// for a statement edited in the window and not estimated again.
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it, vi } from "vitest";

import ApprovalDialog from "@/components/agent/ApprovalDialog";
import { setDict, tr } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import type { ApprovalView, Undo } from "@/lib/agent";
import { planLines } from "@/lib/backup";
import { undoText } from "@/lib/agentText";
import { useAgent } from "@/stores/agent";

// The window drawn as it is after an edit: its first states (the statement in the box, whether
// it is being edited, the estimate and the text it is for) start from `edit.states`.
const edit = vi.hoisted(() => ({ states: null as unknown[] | null, calls: 0 }));
vi.mock("react", async (original) => {
  const react = await original<typeof import("react")>();
  const useState = (init: unknown) => {
    const i = edit.calls++;
    return react.useState(edit.states && i < edit.states.length ? edit.states[i] : init);
  };
  return { ...react, useState };
});
vi.mock("zustand", async (original) => {
  const zustand = await original<typeof import("zustand")>();
  const { createStore } = await import("zustand/vanilla");
  const { useSyncExternalStore } = await import("react");
  type Init = import("zustand").StateCreator<unknown>;
  const make = (init: Init) => {
    const api = createStore<unknown>()(init);
    const use = (select = (s: unknown) => s) => useSyncExternalStore(api.subscribe, () => select(api.getState()), () => select(api.getState()));
    return Object.assign(use, api);
  };
  return { ...zustand, create: (init?: Init) => (init ? make(init) : make) };
});
vi.mock("@/components/ui/dialog", async (original) => {
  const ui = await original<typeof import("@/components/ui/dialog")>();
  const { Content } = await import("@radix-ui/react-dialog");
  return { ...ui, DialogContent: ({ children }: { children: ReactNode }) => <Content>{children}</Content> };
});

afterEach(() => {
  setDict("zh", zh);
  useAgent.setState({ approvals: [] });
  edit.states = null;
});

const now = Date.now();
function view(kind: ApprovalView["kind"], undo: Undo, statement = "UPDATE t SET a = 1 WHERE id = 7"): ApprovalView {
  return {
    id: 7,
    connId: "c1",
    connName: "c1",
    kind,
    environment: "test",
    database: "shop",
    statement,
    reason: "r",
    client: "Claude Code",
    estimate: { rows: null, keys: [], note: null, dryRun: false, undo },
    danger: null,
    createdAt: now,
    expiresAt: now + 60_000,
  };
}

/** The window for `v`; with `edited`, as it is once the statement is changed to that in the box
 * while the estimate shown is still for `estimated`. */
function render(v: ApprovalView, edited?: { text: string; estimated: string }): string {
  useAgent.setState({ approvals: [v] });
  edit.states = edited ? [edited.text, true, { text: edited.estimated, value: v.estimate }] : null;
  edit.calls = 0;
  return renderToStaticMarkup(<ApprovalDialog />);
}

/** The footer's text: what is left of the window before its two buttons. */
function lastLine(html: string): string {
  const at = html.lastIndexOf('<span class="mr-auto');
  return (/>([^<]*)</.exec(html.slice(at))?.[1] ?? "").replace(/&#x27;/g, "'");
}

function footer(v: ApprovalView): string {
  return lastLine(render(v));
}

const myisam: Undo = { kind: "noRollback", tables: [{ schema: "shop", table: "logs", engine: "MyISAM" }] };
const two: Undo = {
  kind: "noRollback",
  tables: [
    { schema: "shop", table: "logs", engine: "MyISAM" },
    { schema: "shop", table: "audit", engine: "" },
  ],
};

describe("the approval window's last line", () => {
  it("zh: says what an error leaves behind", () => {
    expect(footer(view("postgres", { kind: "rollback" }))).toBe("批准后在事务里执行，出错就回滚。");
    expect(footer(view("mysql", myisam))).toBe("表 shop.logs 是 MyISAM，不支持回滚：出错时这张表里已经改的行撤不回来。");
    expect(footer(view("mysql", two))).toBe("这些表不支持回滚：shop.logs（MyISAM）、shop.audit（引擎不明）。出错时这些表里已经改的行撤不回来。");
    expect(footer(view("mysql", { kind: "commits" }, "ALTER TABLE t ADD c int"))).toBe("MySQL 的这类语句（如建表、改表）执行后马上生效，不能回滚。");
    expect(footer(view("mongodb", { kind: "mongodb" }, "db.t.updateMany({}, {$set: {a: 1}})"))).toBe("MongoDB 没有用事务：出错时已经改的文档撤不回来。");
    expect(footer(view("redis", { kind: "redis" }, "SET a 1"))).toBe("Redis 没有回滚。");
    expect(footer(view("mysql", { kind: "unknown" }, "REPLACE INTO t VALUES (1)"))).toBe("查不出出错时能不能全部撤回：可能有改动撤不回来。");
  });

  it("en: says what an error leaves behind", () => {
    setDict("en", en as never);
    expect(footer(view("sqlite", { kind: "rollback" }))).toBe("After approval it runs in a transaction and rolls back on error.");
    expect(footer(view("mysql", myisam))).toBe("Table shop.logs is MyISAM, which can’t roll back: rows already changed in it when an error happens stay changed.");
    expect(footer(view("mysql", two))).toBe("These tables can’t roll back: shop.logs (MyISAM), shop.audit (unknown engine). Rows already changed in them when an error happens stay changed.");
    expect(footer(view("mysql", { kind: "commits" }))).toBe("MySQL applies this kind of statement (such as creating or altering a table) at once; it can’t be rolled back.");
    expect(footer(view("mongodb", { kind: "mongodb" }))).toBe("MongoDB runs it without a transaction: documents already changed when an error happens stay changed.");
    expect(footer(view("redis", { kind: "redis" }))).toBe("Redis has no rollback.");
    expect(footer(view("mysql", { kind: "unknown" }))).toBe("Whether an error can be undone entirely couldn’t be checked: some changes may stay.");
  });

  it("promises a rollback only when the estimate says so", () => {
    for (const [lang, dict, rolls] of [["zh", zh, "出错就回滚"], ["en", en, "rolls back on error"]] as const) {
      setDict(lang, dict as never);
      const others: [ApprovalView["kind"], Undo][] = [["mysql", myisam], ["mysql", two], ["mysql", { kind: "commits" }], ["mongodb", { kind: "mongodb" }], ["redis", { kind: "redis" }], ["mysql", { kind: "unknown" }]];
      for (const [kind, undo] of others) expect(footer(view(kind, undo))).not.toContain(rolls);
      // An edited statement not estimated again: nothing promised yet.
      expect(undoText(null)).not.toContain(rolls);
    }
    setDict("zh", zh);
    expect(undoText(null)).toBe("改过的语句重新预估以后，这里会写出错时能不能撤回。");
    setDict("en", en as never);
    expect(undoText(null)).toBe("Once the edited statement is estimated again, this says whether an error can be undone.");
  });
});

describe("after the statement is edited in the window", () => {
  it("the last line waits for the edited statement to be estimated again", () => {
    const edited = "UPDATE t SET a = 2 WHERE id = 7";
    for (const [lang, dict, again, noEstimate, undo] of [
      ["zh", zh, "改过的语句重新预估以后，这里会写出错时能不能撤回。", "改过的语句还没有预估", "批准后在事务里执行，出错就回滚。"],
      ["en", en, "Once the edited statement is estimated again, this says whether an error can be undone.", "The edited statement has no estimate yet", "After approval it runs in a transaction and rolls back on error."],
    ] as const) {
      setDict(lang, dict as never);
      for (const [kind, said] of [["postgres", undo], ["mysql", undoText(myisam)]] as const) {
        const v = view(kind, kind === "postgres" ? { kind: "rollback" } : myisam);
        const html = render(v, { text: edited, estimated: v.statement });
        // Drawn as edited: the box holds the new text, the estimate is marked as not for it.
        expect(html).toContain(`>${edited}</textarea>`);
        expect(html).toContain(noEstimate);
        expect(lastLine(html)).toBe(again);
        // Estimated again: the estimate's own line.
        const again2 = render(v, { text: edited, estimated: edited });
        expect(again2).not.toContain(noEstimate);
        expect(lastLine(again2)).toBe(said);
      }
    }
  });
});

// MariaDB `DROP DATABASE` of a database holding what no backup holds yet: the window asks for
// "Run Anyway (Other Tables Backed Up)" or "no backup" before it can be approved; over the
// limit as well, only "no backup", the size line shown above it.
describe("a dropped database holding what no backup holds", () => {
  const lost = [{ what: "systemVersioned", names: ["shop.vt"] }];
  const plan = (extra: Record<string, unknown> = {}) => ({
    enabled: true,
    mode: "tables",
    op: "agent",
    tables: [{ schema: null, name: "plain", bytes: 16384, structureOnly: false, cascade: false }],
    notes: [],
    why: null,
    totalBytes: 16384,
    limitBytes: 200 * 1024 * 1024,
    tooBig: false,
    sizeUnknown: false,
    rowsAvailable: false,
    needsDecision: false,
    notBackedUp: lost,
    ...extra,
  });
  /** The window with the backup plan loaded and `choice` made (the states after the estimate's),
   *  shown for more than a second (批准 is disabled before). */
  function withPlan(p: unknown, choice: string | null): string {
    const v = view("mysql", { kind: "rollback" }, "DROP DATABASE shop");
    useAgent.setState({ approvals: [v] });
    edit.states = [v.statement, false, { text: v.statement, value: v.estimate }, false, null, "", false, null, now, p, choice, { key: v.id }];
    edit.calls = 0;
    return renderToStaticMarkup(<ApprovalDialog />);
  }
  const approve = (html: string) => /<button[^>]*>(?:(?!<\/button>)[\s\S])*?批准(?:(?!<\/button>)[\s\S])*?<\/button>/.exec(html.slice(html.lastIndexOf('<span class="mr-auto')))?.[0] ?? "";
  const radios = (html: string) => [...html.matchAll(/<label[^>]*><input type="radio"[^>]*\/>([^<]*)<\/label>/g)].map((m) => m[1]);

  it("can't be approved until run anyway or no backup is chosen", () => {
    const html = withPlan(plan(), null);
    expect(html).toContain(tr("backup.lostOnDrop", { what: tr("backup.lostVersioned", { names: "shop.vt" }) }));
    expect(radios(html)).toEqual([tr("backup.runAnywayLost"), tr("backup.agentSkip")]);
    expect(approve(html)).toContain('disabled=""');
    for (const choice of ["acceptLost", "skip"]) expect(approve(withPlan(plan(), choice))).not.toContain('disabled=""');
  });
  it("over the limit as well: only no backup, the size said", () => {
    const html = withPlan(plan({ tooBig: true, needsDecision: true, totalBytes: 300 * 1024 * 1024 }), null);
    expect(radios(html)).toEqual([tr("backup.agentSkip")]);
    expect(html).toContain(tr("backup.lostOnDrop", { what: tr("backup.lostVersioned", { names: "shop.vt" }) }));
    expect(planLines([plan({ tooBig: true, needsDecision: true, totalBytes: 300 * 1024 * 1024 }) as never]).some((l) => l.asks)).toBe(true);
    expect(approve(html)).toContain('disabled=""');
  });
  it("nothing lost: as before, approved without a choice", () => {
    const html = withPlan(plan({ notBackedUp: undefined }), null);
    expect(radios(html)).toEqual([]);
    expect(approve(html)).not.toContain('disabled=""');
  });
  // What a dropped database or schema holds besides its tables isn't in the backup: said here
  // too, in zh and en, next to what MariaDB can't back up; not for other statements.
  it.each(["zh", "en"] as const)("%s: a dropped database or schema says its functions aren't in the backup", (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const mysql = withPlan(plan(), null);
    expect(mysql).toContain(tr("backup.lostRoutinesDatabase"));
    expect(mysql).toContain(tr("backup.lostOnDrop", { what: tr("backup.lostVersioned", { names: "shop.vt" }) }));
    const pg = { ...view("postgres", { kind: "rollback" }, "DROP SCHEMA app CASCADE") };
    useAgent.setState({ approvals: [pg] });
    edit.states = [pg.statement, false, { text: pg.statement, value: pg.estimate }, false, null, "", false, null, now, plan({ notBackedUp: undefined }), null];
    edit.calls = 0;
    const html = renderToStaticMarkup(<ApprovalDialog />);
    expect(html).toContain(tr("backup.lostRoutinesSchema"));
    const update = { ...view("postgres", { kind: "rollback" }) };
    useAgent.setState({ approvals: [update] });
    edit.states = [update.statement, false, { text: update.statement, value: update.estimate }, false, null, "", false, null, now, plan({ notBackedUp: undefined }), null];
    edit.calls = 0;
    expect(renderToStaticMarkup(<ApprovalDialog />)).not.toContain(tr("backup.lostRoutinesSchema"));
  });
});

// A backup that can't go as planned (over the limit, size unknown) is decided in this window,
// with the choices right below the line; no question comes when it runs. So the line says
// "choose below" here, while the query tab, grid save, design and data diff keep "you'll be
// asked when it runs" (there the question really comes later).
describe("a backup over the limit or of unknown size, in the approval window", () => {
  const base = {
    enabled: true,
    mode: "tables",
    op: "agent",
    tables: [
      { schema: null, name: "big_t", bytes: 5 * 1024 * 1024, structureOnly: false, cascade: false },
      { schema: null, name: "plain_t", bytes: 2.5 * 1024 * 1024, structureOnly: false, cascade: false },
    ],
    notes: [],
    why: null,
    totalBytes: 7.5 * 1024 * 1024,
    limitBytes: 1024 * 1024,
    tooBig: false,
    sizeUnknown: false,
    rowsAvailable: true,
    needsDecision: true,
  };
  const cases = {
    overLimit: { ...base, tooBig: true },
    overLimitRows: { ...base, mode: "rows", tooBig: true, tables: base.tables.map((t) => ({ ...t, rows: 10 })) },
    overLimitDocs: { ...base, mode: "rows", op: "mongoWrite", tooBig: true, tables: [{ schema: null, name: "c", bytes: null, rows: 12, structureOnly: false, cascade: false }] },
    sizeUnknown: { ...base, sizeUnknown: true, totalBytes: null },
  };
  function withPlan(p: unknown): string {
    const v = view("mysql", { kind: "rollback" });
    useAgent.setState({ approvals: [v] });
    edit.states = [v.statement, false, { text: v.statement, value: v.estimate }, false, null, "", false, null, now, p, null];
    edit.calls = 0;
    return renderToStaticMarkup(<ApprovalDialog />);
  }

  it("says to choose below, in zh and en; elsewhere the line is as before", () => {
    for (const [lang, dict, later, below] of [
      ["zh", zh, "执行时会问你怎么办", "请在下面选怎么办"],
      ["en", en, "you’ll be asked when it runs", "choose what to do below"],
    ] as const) {
      setDict(lang, dict as never);
      for (const [key, p] of Object.entries(cases)) {
        const html = withPlan(p);
        const shown = planLines([p as never], { chooseBelow: true }).find((l) => l.asks)!;
        expect(shown.text, `${lang} ${key}`).toContain(below);
        expect(html, `${lang} ${key}`).toContain(shown.text);
        expect(html, `${lang} ${key}`).not.toContain(later);
        // The choice it points at is there.
        expect(html, `${lang} ${key}`).toContain(tr("backup.agentSkip"));
        // Without the option (the query tab and the rest): the old sentence.
        expect(planLines([p as never]).find((l) => l.asks)!.text, `${lang} ${key}`).toContain(later);
      }
    }
  });

  it("en: the tables and their size read as one phrase", () => {
    setDict("en", en as never);
    expect(planLines([cases.overLimit as never], { chooseBelow: true })[0].text).toBe("big_t, plain_t: 7.5 MB, over the 1.0 MB limit for backups before changes; choose what to do below");
    expect(planLines([cases.overLimit as never])[0].text).toBe("big_t, plain_t: 7.5 MB, over the 1.0 MB limit for backups before changes; you’ll be asked when it runs");
    setDict("zh", zh);
    expect(planLines([cases.overLimit as never], { chooseBelow: true })[0].text).toBe("big_t、plain_t 有 7.5 MB，超过改之前备份的上限 1.0 MB，请在下面选怎么办");
  });
});
