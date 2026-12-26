// 1.15.0: saving documents in the grid goes through the automatic backup: the preview says how
// many documents are backed up first, and the same questions as for tables are asked.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import type { BackupPlan, Entry, TablePreview } from "@/lib/backup";
import { atomicNote, contentText, planLine, sourceText } from "@/lib/backup";
import type { DocEdits } from "@/lib/docEdit";

const calls: { cmd: string; args: Record<string, unknown> }[] = [];
let answer: (cmd: string, args: Record<string, unknown>) => unknown = () => null;
vi.mock("@tauri-apps/api/core", async (original) => ({
  ...(await original<object>()),
  invoke: async (cmd: string, args: Record<string, unknown>) => {
    calls.push({ cmd, args });
    return answer(cmd, args);
  },
}));

const MB = 1024 * 1024;
const plan = (extra: Partial<BackupPlan> = {}, rows = 3): BackupPlan => ({
  enabled: true, mode: "rows", op: "mongoWrite", notes: [], why: null, totalBytes: 900, limitBytes: 200 * MB, tooBig: false, sizeUnknown: false, rowsAvailable: false, needsDecision: false,
  tables: [{ schema: "shop", name: "orders", bytes: 900, rows, structureOnly: false, cascade: false }],
  ...extra,
});
const big = plan({ totalBytes: 300 * MB, tooBig: true, rowsAvailable: true, needsDecision: true });
const edits: DocEdits = { updates: {}, inserts: [], deletes: { a: { original: "{}" }, b: { original: "{}" } } } as unknown as DocEdits;

beforeEach(() => {
  calls.length = 0;
  setDict("zh", zh);
});
afterEach(() => setDict("zh", zh));

describe("what the save preview says", () => {
  it("backed up: how many documents, and no 「无法撤销」", async () => {
    const { riskOf } = await import("./docEdits");
    expect(planLine(plan())).toEqual({ text: "改之前会先备份这 3 份文档", tone: "ok" });
    expect(riskOf(edits, plan())).toBe("这次保存会删除 2 份文档。");
    setDict("en", en);
    expect(planLine(plan())?.text).toBe("Backs up the 3 documents it changes first");
    expect(planLine(plan({}, 1))?.text).toBe("Backs up the document it changes first");
  });
  it("turned off, over the limit, or not known: no backup is promised", async () => {
    const { riskOf } = await import("./docEdits");
    const off = plan({ enabled: false, mode: "none", tables: [] });
    expect(planLine(off)).toEqual({ text: "这个连接关掉了改之前自动备份", tone: "off" });
    expect(planLine(big)).toMatchObject({ tone: "warn", asks: true, text: "要改的 3 份文档有 300.0 MB，超过改之前备份的上限 200.0 MB，执行时会问你怎么办" });
    for (const p of [off, big, null]) expect(riskOf(edits, p)).toBe("这次保存会删除 2 份文档，执行后无法撤销。");
  });
});

describe("the save and its question", () => {
  const run = async (picked: string | null) => {
    const { api } = await import("@/lib/api");
    const { useBackupAsk } = await import("./backupAsk");
    let asked = 0;
    const un = useBackupAsk.subscribe((s) => {
      if (!s.current) return;
      asked += 1;
      const { resolve } = s.current;
      useBackupAsk.setState({ current: null });
      resolve(picked as never);
    });
    const r = await api.mongoDocSave("s", { key: "k", database: null }, "shop", "orders", [{ op: "delete", original: "{}" }]).then(() => "saved", (e: { code: string }) => e.code);
    un();
    return { r, asked, choices: calls.filter((c) => c.cmd === "mongo_doc_save").map((c) => c.args.backup) };
  };
  it.each(["BACKUP_DECISION", "BACKUP_FAILED"])("%s: skip runs it without a backup, cancel doesn't run it", async (code) => {
    answer = (_, a) => {
      if (a.backup === null) throw { kind: "query", message: "x", code, data: { backupPlan: big } };
      return { applied: [], statements: 1, elapsedMs: 1 };
    };
    expect(await run("skip")).toEqual({ r: "saved", asked: 1, choices: [null, "skip"] });
    calls.length = 0;
    expect(await run(null)).toEqual({ r: "BACKUP_NOT_RUN", asked: 1, choices: [null] });
    calls.length = 0;
    expect(await run("rowsOnly")).toEqual({ r: "saved", asked: 1, choices: [null, "rowsOnly"] });
  });
  it("「再试一次」 runs it as planned again", async () => {
    let n = 0;
    answer = () => {
      n += 1;
      if (n < 4) throw { kind: "query", message: "x", code: "BACKUP_FAILED", data: { backupPlan: plan(), cause: "x", causeCode: "50 MaxTimeMSExpired" } };
      return { applied: [], statements: 1, elapsedMs: 1 };
    };
    expect(await run("retry")).toEqual({ r: "saved", asked: 3, choices: [null, null, null, null] });
  });
});

describe("the restore preview of some documents", () => {
  const t = (extra: Partial<TablePreview> = {}) => ({ method: "merge", exists: true, partial: "{ _id: … }", backupRows: 3, missingRows: 2, changedRows: 1, ...extra }) as TablePreview;
  it("says only these documents are restored", async () => {
    const { changeNotes, methodText } = await import("@/components/backup/PreviewPane");
    expect(changeNotes(t(), true).map((n) => n.text)).toEqual([
      "这份备份只有当时要改的 3 份文档：只恢复这 3 份文档，其他不动。",
      "备份里有、现在没有的 2 份文档会补回来",
      "其中 1 份文档在备份之后被改过，会改回备份时的样子",
    ]);
    expect(changeNotes(t({ exists: false, method: "create" }), true)[0]?.text).toContain("里面只有这 3 份文档");
    expect(methodText(t(), false, true)).toBe("按 _id 逐份改回、补上缺的文档");
    expect(changeNotes(t(), false)[0]?.text).toBe(zh.backup.partialNote);
    expect(atomicNote("mongodb", false, true)).toBe(zh.backup.notAtomicDocs);
    expect(atomicNote("mongodb", false)).toBe(zh.backup.notAtomicMongo);
    setDict("en", en);
    expect(changeNotes(t({ backupRows: 1, missingRows: 0, changedRows: 0 }), true)[0]?.text).toBe("This backup has only the 1 document about to change: only 1 document will be restored, and the others are left alone.");
  });
  it("says documents, not rows, in the list", () => {
    const e = { kind: "mongodb", content: "rows", source: { type: "beforeChange", op: "gridDelete", targets: ["orders"] } } as unknown as Entry;
    expect(sourceText(e)).toBe("在表格里删除 orders 的文档之前");
    expect(contentText("rows", "mongodb")).toBe("部分文档");
    expect(contentText("rows", "postgres")).toBe("部分行");
  });
});
