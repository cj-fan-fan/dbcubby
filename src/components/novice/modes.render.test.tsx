// @vitest-environment node
// 新手界面 (1.15.0): no protection depends on the interface mode. Every confirmation and
// production limit renders the same in full and simple mode — title, message, statements,
// backup lines, 输入表名, options, buttons — after switching modes three times; simple mode only
// adds the plain summary line at the top. And the files that ask for confirmation don't read the
// mode (the few that do are listed with what they use it for).
import type { ReactElement, ReactNode } from "react";
import fs from "node:fs";
import path from "node:path";
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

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

vi.mock("@/components/ui/dialog", async (original) => {
  const ui = await original<typeof import("@/components/ui/dialog")>();
  const { Content } = await import("@radix-ui/react-dialog");
  return { ...ui, DialogContent: ({ children }: { children: ReactNode }) => <Content>{children}</Content> };
});

vi.mock("@/lib/api", async (original) => {
  const m = await original<typeof import("@/lib/api")>();
  const fail = () => Promise.reject(new Error("n115 no backend"));
  const api = new Proxy(m.api, {
    get: (t, k) => {
      if (k === "tableOpPreview") return () => Promise.resolve({ statements: ['DROP TABLE "public"."n115_orders"'], notes: ["n115 note"] });
      if (k === "noviceSet") return fail;
      const v = (t as Record<string | symbol, unknown>)[k];
      return typeof v === "function" ? fail : v;
    },
  });
  return { ...m, api };
});

vi.mock("@/lib/backup", async (original) => {
  const m = await original<typeof import("@/lib/backup")>();
  return {
    ...m,
    planForTables: () => Promise.resolve({}),
    planLines: () => [{ text: "n115 backed up first", tone: "ok" }],
    backupApi: { ...m.backupApi, usage: () => Promise.resolve({ byConn: [{ connId: "n115_prod", count: 2, bytes: 2048 }] }), plan: () => Promise.reject(new Error("n115")) },
  };
});

const pg = (id: string, environment: "prod" | "test") => ({ id, name: id, kind: "postgres", environment, host: "localhost", port: 5432, user: "u", database: "shop" });

const tick = () => new Promise((r) => setTimeout(r, 0));

function setMode(mode: "simple" | "full") {
  // As the store does at once (the file and native menu follow over IPC, not here).
  useNovice.setState({ mode, loaded: true, confirmSummaryInFull: false });
}

/** The dialog's text without the plain summary box. */
function strip(html: string): string {
  return html
    .replace(/<div[^>]*data-testid="confirm-summary"[^>]*>[\s\S]*?<\/span><\/div>/, "")
    .replace(/<div[^>]*data-testid="preview-summary"[^>]*>[\s\S]*?<\/span><\/div>/, "")
    .replace(/radix-:[A-Za-z0-9]+:/g, "radix");
}

async function renderIn(mode: "simple" | "full", host: () => ReactElement, ask: () => Promise<unknown>): Promise<string> {
  setMode(mode);
  void ask();
  for (let i = 0; i < 20; i++) await tick();
  return renderToStaticMarkup(host());
}

async function sameInBothModes(name: string, host: () => ReactElement, ask: () => Promise<unknown>, expectInText: RegExp[]) {
  const full = await renderIn("full", host, ask);
  expect(full, name).not.toContain('data-testid="confirm-summary"');
  expect(full, name).not.toContain('data-testid="preview-summary"');
  for (const re of expectInText) expect(full, name).toMatch(re);
  // full → simple → full → simple: three switches.
  const seen: Record<string, string> = { full };
  for (const mode of ["simple", "full", "simple"] as const) {
    const html = await renderIn(mode, host, ask);
    seen[mode] = html;
    expect(strip(html), `${name} in ${mode}`).toBe(strip(full));
  }
  // Simple mode adds the summary (when the dialog has something to summarize).
  return seen.simple;
}

beforeAll(() => {
  setDict("zh", zh);
  useConnections.setState({ configs: [pg("n115_prod", "prod") as never, pg("n115_test", "test") as never], loaded: true });
  const error = console.error;
  vi.spyOn(console, "error").mockImplementation((...args: unknown[]) => {
    if (typeof args[0] === "string" && args[0].includes("useLayoutEffect does nothing on the server")) return;
    error(...args);
  });
});
afterAll(() => {
  setDict("zh", zh);
  useNovice.setState({ mode: "full" });
});

describe("confirmations are the same in both modes (switched 3 times)", () => {
  it.each(["zh", "en"] as const)("%s: whole-table statements, Mongo/Redis commands, production writes, drop/empty table, save preview on production", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const { ConfirmHost } = await import("@/components/ui/confirm");
    const { confirmDangers, confirmDangerousCommand } = await import("@/components/run/runCheck");
    const { confirmProdWrite } = await import("@/components/ui/confirm");
    const { findDangers } = await import("@/lib/sqlDanger");
    const { runTableOp } = await import("@/stores/tableOps");
    const { showSqlPreview, SqlPreviewHost } = await import("@/components/tabs/SqlPreviewDialog");
    const host = () => <ConfirmHost />;

    const dangers = findDangers([{ sql: "DELETE FROM n115_orders" }], "postgres");
    expect(dangers).toHaveLength(1);
    for (const prod of [false, true]) {
      const simple = await sameInBothModes(`dangers prod=${prod}`, host, () => confirmDangers({ connId: prod ? "n115_prod" : "n115_test", database: "shop", kind: "postgres", prod }, dangers, 1), [/DELETE FROM n115_orders/]);
      expect(simple).toContain('data-testid="confirm-summary"');
      await sameInBothModes(`mongo/redis prod=${prod}`, host, () => confirmDangerousCommand({ prod, items: [{ text: "FLUSHDB", notes: ["n115"] }], message: "n115 message" }), [/FLUSHDB/, /n115 message/]);
    }
    await sameInBothModes("production write", host, () => confirmProdWrite(true, "n115 what", "UPDATE n115_orders SET x = 1"), [/n115 what/, /UPDATE n115_orders/]);
    // Not production: no question at all, in either mode.
    for (const mode of ["full", "simple", "full", "simple"] as const) {
      setMode(mode);
      await expect(confirmProdWrite(false, "n115")).resolves.toBe(true);
    }

    const ref = { database: "shop", schema: "public", name: "n115_orders" };
    const drop = await sameInBothModes("drop table on production", host, () => runTableOp("n115_prod", ref, "drop"), [/DROP TABLE/, /n115 backed up first/, /n115 note/]);
    // 输入表名 stays on production.
    expect(drop).toMatch(/<input[^>]*>/);
    expect(drop).toMatch(/disabled=""/);
    await sameInBothModes("empty table", host, () => runTableOp("n115_test", ref, "truncate"), [/DROP TABLE/, /n115 backed up first/]);

    const preview = await sameInBothModes("save preview on production", () => <SqlPreviewHost />, () => showSqlPreview({ statements: [{ sql: "UPDATE n115_orders SET x = 1 WHERE id = 1", op: "update" }], table: [ref] as never, connName: "n115_prod", prod: true, confirm: "Save", manual: false } as never), [/UPDATE n115_orders/]);
    // Simple mode says plainly what the save changes, and that it is production.
    const said = preview.match(/data-testid="preview-summary"[\s\S]*?<\/span><\/div>/)?.[0] ?? "";
    expect(said, "preview summary").not.toBe("");
    const text = said.replace(/<[^>]+>/g, "").replace(/<!-- -->/g, "");
    expect(text).toContain(tr("plain.previewSummary", { table: "n115_orders", parts: tr("plain.previewUpdate", { n: 1 }) }));
    expect(text).toContain(tr("plain.confirmProd"));
    if (lang === "zh") expect(text).toContain("会在 n115_orders 里改 1 行。");
    else expect(text).toContain("This will change 1 row in n115_orders.");
  });

  it("the summary box shows in simple mode, and in full mode only when switched on", async () => {
    const { ConfirmHost, confirmProdWrite } = await import("@/components/ui/confirm");
    setMode("full");
    useNovice.setState({ confirmSummaryInFull: true });
    void confirmProdWrite(true, "n115");
    await tick();
    expect(renderToStaticMarkup(<ConfirmHost />)).toContain('data-testid="confirm-summary"');
  });
});

describe("confirmations and previews", () => {
  const req = (extra: object) => ({ statements: [{ op: "delete", sql: "x" }], table: { database: "d", schema: null, name: "n115_a" }, prod: false, manual: false, ...extra }) as never;
  it("can't be decided yet isn't called not backed up", async () => {
    setDict("zh", zh);
    const { confirmSummary } = await import("@/components/ui/confirm");
    const asks = confirmSummary({ tone: "danger", backup: [{ text: "估不出 a 有多大，执行时会问你怎么办", tone: "warn", asks: true }] });
    expect(asks).toContain(tr("plain.confirmBackupAsks"));
    expect(asks).not.toContain(tr("plain.confirmNotBackedUp"));
    // Off for the connection: really not backed up.
    expect(confirmSummary({ tone: "danger", backup: [{ text: "x", tone: "off" }] })).toContain(tr("plain.confirmNotBackedUp"));
    expect(confirmSummary({ tone: "danger", backup: [{ text: "x", tone: "ok" }] })).toContain(tr("plain.confirmBackedUp"));
  });
  // Backed up, with lines below naming what isn't (a dropped database's sequences, a schema's
  // functions): "a mistake can be undone" isn't promised for those. Known not to be possible
  // (another PostgreSQL database dropped, a system-versioned table…): said so, not "can't be
  // decided yet"; the other reasons as before.
  it.each(["zh", "en"] as const)("%s: what isn't backed up, and what can't be, are said as they are", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const { confirmSummary } = await import("@/components/ui/confirm");
    const ok = { text: "a", tone: "ok" as const };
    const lost = { text: "b", tone: "warn" as const, lost: true };
    const some = confirmSummary({ tone: "danger", backup: [ok, lost] });
    expect(some).toContain(tr("plain.confirmBackedUpExceptLost"));
    expect(some).not.toContain(tr("plain.confirmBackedUp"));
    expect(confirmSummary({ tone: "danger", backup: [ok] })).toContain(tr("plain.confirmBackedUp"));
    const cant = { text: "c", tone: "warn" as const, asks: true, cantBackUp: true };
    const asks = { text: "d", tone: "warn" as const, asks: true };
    expect(confirmSummary({ tone: "danger", backup: [cant] })).toContain(tr("plain.confirmCantBackUp"));
    expect(confirmSummary({ tone: "danger", backup: [cant] })).not.toContain(tr("plain.confirmBackupAsks"));
    for (const b of [[asks], [cant, asks]]) expect(confirmSummary({ tone: "danger", backup: b })).toContain(tr("plain.confirmBackupAsks"));
    setDict("zh", zh);
  });
  it("the save's preview says what foreign keys take along", async () => {
    setDict("zh", zh);
    const { previewSummary } = await import("@/components/tabs/SqlPreviewDialog");
    expect(previewSummary(req({ backup: { along: ["还会连带删掉 n115_b 表里 3 行，一起备份"], asks: [] } }))).toBe("会在 n115_a 里删 1 行。还会连带删掉 n115_b 表里 3 行，一起备份。");
  });
  it("production with manual commit says one thing, not two", async () => {
    setDict("zh", zh);
    const { previewSummary } = await import("@/components/tabs/SqlPreviewDialog");
    expect(previewSummary(req({ prod: true, manual: true }))).toBe("会在 n115_a 里删 1 行。这是生产库，真实用户正在用。保存后事务还开着，提交以后才会影响他们。");
    expect(previewSummary(req({ manual: true }))).toContain(tr("plain.previewManual"));
    expect(previewSummary(req({ prod: true }))).toContain(tr("plain.confirmProd"));
  });
  it("the glossary's keys leave an input method's alone; the typo question starts on 取消", () => {
    const g = fs.readFileSync(path.join(__dirname, "GlossaryDialog.tsx"), "utf8");
    expect(g).toMatch(/const onKey = [^\n]*\n(\s*\/\/[^\n]*\n)*\s*if \(e\.nativeEvent\.isComposing \|\| e\.keyCode === 229\) return;/);
    const run = fs.readFileSync(path.join(__dirname, "../run/runCheck.ts"), "utf8");
    expect(run).toMatch(/confirmLabel: tr\("run\.runAnyway"\),\s*focusCancel: true,/);
    const confirm = fs.readFileSync(path.join(__dirname, "../ui/confirm.tsx"), "utf8");
    expect(confirm).toContain("risky || current.focusCancel ? cancelRef : okRef");
  });
});

describe("table data in simple mode", () => {
  it("is read-only until 编辑, and editing goes through the same save path as full mode", () => {
    const view = fs.readFileSync(path.join(__dirname, "../tabs/TableTabView.tsx"), "utf8");
    // The lock only adds a read-only reason; it never replaces the save / confirmation path.
    expect(view).toMatch(/const lockedByMode = useNovice\(\(s\) => s\.mode === "simple" && !s\.editing\[tab\.id\]\)/);
    // Unsaved edits or an open transaction are never locked away (editsKeep.render.test.tsx).
    expect(view).toMatch(/const locked = lockedByMode && count === 0 && !open;/);
    const grid = fs.readFileSync(path.join(__dirname, "../grid/TableGrid.tsx"), "utf8");
    // Choosing the mode in Settings is recorded as "settings", not as the first-run answer.
    const settings = fs.readFileSync(path.join(__dirname, "../settings/SettingsDialog.tsx"), "utf8");
    expect(settings).toMatch(/onChange=\{\(\) => \{\s*void run\(n\.setMode\(value\)\);\s*keepEditsOnSwitch\(value\);\s*\}\}/);
    expect(settings).not.toMatch(/setMode\(value, true\)/);
    expect(grid).toMatch(/novice\.lockedReason/);
  });
});

describe("files that ask for confirmation don't read the mode", () => {
  /** Those that do, and what for (none of it decides whether a question is asked). */
  const READS_MODE: Record<string, string> = {
    "components/ui/confirm.tsx": "the plain summary line on top",
    "components/tabs/SqlPreviewDialog.tsx": "the plain summary line on top of a save's preview",
    "components/sidebar/ConnectionTree.tsx": "which right-click menu shows; both call the same actions",
    "components/settings/SettingsDialog.tsx": "the 界面 settings",
    "components/grid/noviceDisplay.tsx": "names and display rules (asks only to report a failed save)",
  };
  const root = path.join(__dirname, "../..");
  const files: string[] = [];
  const walk = (dir: string) => {
    for (const f of fs.readdirSync(dir)) {
      const p = path.join(dir, f);
      if (fs.statSync(p).isDirectory()) walk(p);
      else if (/\.tsx?$/.test(f) && !/\.test\.tsx?$/.test(f)) files.push(p);
    }
  };
  walk(root);
  it("only the listed ones", () => {
    const asks = files.filter((f) => /confirmAction\(|confirmWithOption\(|confirmDangers\(|confirmProdWrite\(|confirmDangerousCommand\(|showSqlPreview\(/.test(fs.readFileSync(f, "utf8")));
    expect(asks.length).toBeGreaterThan(30);
    const readers = asks.map((f) => path.relative(root, f)).filter((f) => /useNovice|stores\/novice/.test(fs.readFileSync(path.join(root, f), "utf8")));
    expect(readers.sort()).toEqual(Object.keys(READS_MODE).sort());
  });
});
