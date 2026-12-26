import { afterAll, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { loadLang, tr } from "@/i18n";
import { backed } from "@/lib/api";
import {
  atomicNote,
  type BackupPlan,
  type DriftReport,
  dotJoin,
  driftSentence,
  type Entry,
  errorCodeText,
  filterText,
  hasFilterTable,
  leftOutNotes,
  locksTables,
  lostLine,
  namesText,
  notBackedUpNotes,
  outcomeText,
  partBatchText,
  restoreErrorText,
  routinesLine,
  type Unfinished,
  repairedLine,
  unfinishedHint,
  unfinishedLines,
  planLine,
  planLines,
  planOf,
  cascadeRowText,
  cascadeText,
  decisionText,
  type Preview,
  rowsLost,
  savePlanLines,
  sinceText,
  sourceText,
  sourceTitle,
  tableText,
  unknownOwnSentence,
  usageLine,
  whyHint,
  whyText,
} from "@/lib/backup";
import { useBackupAsk } from "@/stores/backupAsk";

const plan = (p: Partial<BackupPlan>): BackupPlan => ({
  enabled: true,
  mode: "tables",
  op: "truncate",
  tables: [{ schema: "public", name: "orders", bytes: 1_258_291, rows: 1203, structureOnly: false }] as BackupPlan["tables"],
  notes: [],
  why: null,
  totalBytes: 1_258_291,
  limitBytes: 200 * 1024 * 1024,
  tooBig: false,
  sizeUnknown: false,
  rowsAvailable: false,
  needsDecision: false,
  ...p,
});

const NOW = new Date(2026, 11, 13, 10, 0).getTime();
const YESTERDAY_1520 = new Date(2026, 11, 12, 15, 20).getTime();

const report: DriftReport = {
  connId: "c",
  database: "app",
  sinceMs: YESTERDAY_1520,
  foundMs: NOW,
  changes: [
    { what: "columnGone", column: "phone", schema: "public", table: "users", approx: false, own: false, backup: null },
    { what: "emptied", from: 1203, schema: "public", table: "orders", approx: false, own: false, backup: "b1" },
    { what: "tableNew", schema: "public", table: "mine", approx: false, own: true, backup: null },
  ] as DriftReport["changes"],
};

describe("backup texts (zh)", () => {
  it("says what is backed up first", () => {
    expect(planLine(plan({}))?.text).toBe("改之前会先备份 orders（1.2 MB）");
    expect(planLine(plan({ tables: [{ schema: null, name: "t", structureOnly: true }] as BackupPlan["tables"] }))?.text).toBe("改之前会先备份 t 的结构");
    expect(planLine(plan({ mode: "unknown", tables: [] }))).toEqual({ text: "看不出会改哪些表，这次没有自动备份", tone: "warn", asks: true });
    expect(planLine(plan({ enabled: false }))?.tone).toBe("off");
    expect(planLine(plan({ mode: "none" }))).toBeNull();
    expect(planLine(plan({ tooBig: true, totalBytes: 300 * 1024 * 1024 }))?.tone).toBe("warn");
  });
  it("says temporary tables aren't backed up, even when nothing else is", () => {
    const tmp = { type: "temporary" as const, table: "tmp_x" };
    expect(planLines([plan({ mode: "none", tables: [], notes: [tmp] })])).toEqual([{ text: "tmp_x 是临时表，临时表不备份", tone: "off" }]);
    expect(planLines([plan({ notes: [tmp, { type: "trigger", table: "orders" }] })]).map((l) => l.text)).toContain("tmp_x 是临时表，临时表不备份");
    expect(planLines([plan({ mode: "none", tables: [], notes: [{ type: "trigger", table: "orders" }] })])).toEqual([]);
  });
  it("says when the total can't come under the limit, and counts set-aside files", () => {
    const MB = 1024 * 1024;
    expect(usageLine({ totalBytes: 5 * MB, byConn: [] }, 10 * MB)).toEqual({ text: "备份一共占用 5.0 MB", warn: false });
    const stuck = usageLine({ totalBytes: 12 * MB, byConn: [], setAsideBytes: 2 * MB, stuckOverLimit: true }, 10 * MB);
    expect(stuck.warn).toBe(true);
    expect(stuck.text).toMatch(/^备份占用 12.0 MB，超过上限 10.0 MB，但自动清理删不下去了：最近 7 天内的改之前备份/);
    expect(stuck.text).toMatch(/（其中放在一边的备份 2.0 MB）$/);
  });
  it("merges equal lines", () => {
    expect(planLines([plan({}), plan({}), null])).toHaveLength(1);
  });
  it("hides the default schema", () => {
    expect(tableText({ schema: "public", name: "a" })).toBe("a");
    expect(tableText({ schema: "app", name: "a" })).toBe("app.a");
  });
  it("words outside changes, own changes left out", () => {
    expect(sinceText(YESTERDAY_1520, NOW)).toBe("昨天 15:20");
    expect(driftSentence(report, NOW)).toBe("昨天 15:20 以后：users 表少了 phone 列；orders 表被清空了（1,203 行 → 0 行）。");
    const approx = { ...report, changes: [{ ...report.changes[1], approx: true }] };
    expect(driftSentence(approx, NOW)).toContain("大约 1,203 行");
  });
  it("names where a backup came from", () => {
    const e = { source: { type: "beforeChange", op: "truncate", targets: ["orders"], statement: null, client: null } } as unknown as Entry;
    expect(sourceText(e)).toContain("orders");
    // One backup per "Run SQL File" run.
    const f = { source: { type: "beforeChange", op: "sqlFile", targets: ["orders", "items"], statement: "migrate.sql", client: null } } as unknown as Entry;
    expect(sourceText(f)).toBe("执行 migrate.sql 之前（orders、items）");
    // Hovering shows the statement too (not the file's name twice).
    const u = { source: { type: "beforeChange", op: "update", targets: ["orders"], statement: "UPDATE orders SET v = 1", client: null } } as unknown as Entry;
    expect(sourceTitle(u)).toBe("UPDATE orders 之前\nUPDATE orders SET v = 1");
    expect(sourceTitle(f)).toBe(sourceText(f));
  });
  it("English names the table early (1.17.0: the list cut it off)", async () => {
    await loadLang("en");
    const e = (op: string) => ({ kind: "mysql", source: { type: "beforeChange", op, targets: ["orders"], statement: null, client: null } }) as unknown as Entry;
    expect(sourceText(e("gridEdit"))).toBe("Before editing orders");
    expect(sourceText(e("alterTable"))).toBe("Before altering orders");
    expect(sourceText(e("query"))).toBe("Before a statement (orders)");
    expect(sourceText({ source: { type: "beforeRestore" } } as unknown as Entry)).toBe("Before restore");
    await loadLang("zh");
  });
  // Two backups of the same name can be made the same minute (an import done twice, a restore
  // tried again): a result or an error names its own to the second.
  const at1205 = new Date(2026, 5, 1, 12, 1, 5).getTime();
  const restoreBefore = { createdMs: at1205, kind: "redis", source: { type: "beforeRestore", restoreOf: "b1", created: [] }, tables: [{ name: "db0" }] } as const;
  const importBefore = { createdMs: at1205, kind: "redis", source: { type: "beforeChange", op: "import", targets: [], statement: null, client: null }, tables: [{ name: "db12" }] } as const;
  const today = async (body: () => Promise<void>) => {
    vi.useFakeTimers({ now: new Date(2026, 5, 1, 12, 30), toFake: ["Date"] });
    try {
      await body();
    } finally {
      vi.useRealTimers();
      await loadLang("zh");
    }
  };
  it("a restore or undo whose connection dropped while keys were being written: what may have become of them, and which backup has the old values, named to the second", () =>
    today(async () => {
      const e = { kind: "connection", message: "broken pipe", data: { partBatch: { replace: true }, before: restoreBefore } } as const;
      // The server's words get a full stop of ours, and what dropped is said.
      expect(restoreErrorText(e)).toBe("broken pipe。连接断开（或者服务器没有响应）时，正在写的那一批 key 里，有的可能已经改了，有的可能已经删掉、新的还没写进去。原来的值在这次恢复之前自动做的那份备份里（备份列表里 12:01:05 的“恢复之前”）：连接好了以后，在备份列表里把那份恢复一次，就能放回去。也可以再试一次；再试以后，那次的“撤销”只回到现在（断开以后）的样子，要回到恢复之前，恢复上面说的那份备份。");
      // An undo: the backup it made; trying it again goes back to before the restore.
      expect(restoreErrorText(e, true)).toBe("broken pipe。连接断开（或者服务器没有响应）时，正在写的那一批 key 里，有的可能已经改了，有的可能已经删掉、新的还没写进去。原来的值在这次撤销之前自动做的那份备份里（备份列表里 12:01:05 的“恢复之前”）：连接好了以后，在备份列表里把那份恢复一次，就能放回去；也可以再试一次。");
      // The message of a sentinel that reconnected ends with its own stop: nothing added, no space.
      expect(restoreErrorText({ ...e, message: "连接断开过，已重新连接到主节点。" })).toMatch(/^连接断开过，已重新连接到主节点。连接断开（或者服务器没有响应）时/);
      // Any other error: its message, as before.
      expect(restoreErrorText({ kind: "query", message: "boom" })).toBe("boom");
      expect(partBatchText({ kind: "query", message: "boom" }, "restore")).toBeNull();
      await loadLang("en");
      expect(restoreErrorText(e)).toBe("broken pipe. In the batch of keys being written when the connection dropped (or the server stopped answering), some may have been changed already, and some may have been deleted without the new value written yet. The old values are in the backup made automatically just before this restore (“Before restore”, 12:01:05, in the backup list): once the connection is back, restore that backup from the list to put them back. You can also try again; undoing that restore then only goes back to how things are now, after the drop: to get back to before this restore, restore the backup named above.");
      expect(restoreErrorText(e, true)).toBe("broken pipe. In the batch of keys being written when the connection dropped (or the server stopped answering), some may have been changed already, and some may have been deleted without the new value written yet. The old values are in the backup made automatically just before this undo (“Before restore”, 12:01:05, in the backup list): once the connection is back, restore that backup from the list to put them back, or try again.");
    }));
  it("an import whose connection dropped names its backup to the second; keys skipped: importing again with Skip doesn't complete keys written in part", () =>
    today(async () => {
      const replace = { kind: "connection", message: "broken pipe", data: { partBatch: { replace: true }, before: importBefore } } as const;
      const skip = { kind: "connection", message: "broken pipe", data: { partBatch: { replace: false } } } as const;
      expect(partBatchText(replace, "import")).toBe("连接断开（或者服务器没有响应）时，正在写的那一批 key 里，有的可能已经改了，有的可能已经删掉、新的还没写进去。原来的值在导入之前自动做的那份备份里（备份列表里 12:01:05 的“导入覆盖 db12 之前”）：连接好了以后，在备份列表里把那份恢复一次，就能放回去（导入之前就有的 key 都会回到导入之前的样子）；也可以照这个文件再导入一次。");
      // As the summary of a finished import says it.
      expect(partBatchText(skip, "import")).toBe("连接断开（或者服务器没有响应）时，正在写的那一批 key 里，有的可能已经写进去了，有的可能只写了一部分。再导入一次时选“跳过”，只写了一部分的 key 会被当成已经导入过，不会补上；要补完整，“已存在的 key”请选“覆盖”，导入之前就有的 key 也会被覆盖。");
      expect(partBatchText(skip, "datagen")).toBe("连接断开（或者服务器没有响应）时，正在写的那一批 key 里，有的可能已经写进去了，有的可能只写了一部分。再生成一次时不选“覆盖”的话，只写了一部分的 key 会被当成已经存在而跳过，不会补上；要补完整，请选“覆盖”，生成之前就有的同名 key 也会被覆盖。");
      await loadLang("en");
      expect(partBatchText(replace, "import")).toBe("In the batch of keys being written when the connection dropped (or the server stopped answering), some may have been changed already, and some may have been deleted without the new value written yet. The old values are in the backup made automatically before the import (“Before importing into db12”, 12:01:05, in the backup list): once the connection is back, restore that backup from the list to put them back (keys that were there before the import all go back to how they were then), or import this file again.");
      expect(partBatchText(skip, "import")).toBe("In the batch of keys being written when the connection dropped (or the server stopped answering), some may have been written already, and some only in part. If you import again with Skip, keys written only in part are taken as already imported and not completed; to complete them, choose Overwrite under Existing keys, which also overwrites keys that were there before the import.");
      expect(partBatchText(skip, "datagen")).toBe("In the batch of keys being written when the connection dropped (or the server stopped answering), some may have been written already, and some only in part. If you generate again without “Overwrite existing keys with the same name”, keys written only in part are skipped as already there and not completed; to complete them, choose it, which also overwrites keys of the same name that were there before.");
    }));
  it("keys the batches written before left gone or maybe in part are said as a finished run says them, then what the backup named does to them", () =>
    today(async () => {
      const oom = "OOM command not allowed when used memory > 'maxmemory'.";
      const noperm = "NOPERM this user has no permissions to run the 'pexpire' command";
      const earlier = { gone: { count: 80, keys: ["k1", "k2", "k3", "k4", "k5"], reason: oom }, partly: { count: 2, keys: ["h1", "h2"], reason: noperm } };
      const err = (data: Record<string, unknown>) => ({ kind: "connection", message: "broken pipe", data }) as const;
      const cases = (sep: string, said: string, back: string, none: string, undoBack: string) => {
        // With the backup made before the import, or before the restore: restoring it puts back
        // the keys gone and those that were there before; keys that weren't there before stay
        // (up to 2.0.0 it said they would all come back).
        for (const [before, of] of [[importBefore, "import"], [restoreBefore, "restore"]] as const) {
          const base = partBatchText(err({ partBatch: { replace: true }, before }), of);
          expect(partBatchText(err({ partBatch: { replace: true }, before, earlier }), of)).toBe(`${base}${sep}${said}${back}`);
        }
        // An undo writes back only keys that were there before the restore: all of them come back.
        const base = partBatchText(err({ partBatch: { replace: true }, before: restoreBefore }), "undo");
        expect(partBatchText(err({ partBatch: { replace: true }, before: restoreBefore, earlier }), "undo")).toBe(`${base}${sep}${said}${undoBack}`);
        // Without one, and test data: their old values are gone for good.
        expect(partBatchText(err({ partBatch: { replace: true }, earlier }), "import")).toBe(`${partBatchText(err({ partBatch: { replace: true } }), "import")}${sep}${said}${none}`);
        expect(partBatchText(err({ partBatch: { replace: true }, earlier }), "datagen")).toBe(`${partBatchText(err({ partBatch: { replace: true } }), "datagen")}${sep}${said}${none}`);
      };
      cases(
        "",
        "前面写完的几批里，80 个 key 原来的已经删掉，新的没写进去，现在库里没有了：k1、k2、k3、k4、k5，还有 75 个没有列出来。k1 的原因：OOM command not allowed when used memory > 'maxmemory'. 前面写完的几批里，2 个 key 可能只写了一部分：h1、h2。h1 的原因：NOPERM this user has no permissions to run the 'pexpire' command。",
        "恢复上面说的那份备份，没了的 key 和原来就有的 key 会回到原来的样子；原来没有的 key 还留着，可能只写了一部分。",
        "它们原来的值没有备份，找不回来。",
        "恢复上面说的那份备份，它们都会回来。",
      );
      // Keys skipped: those in part, then importing again as it says; nothing about old values.
      expect(partBatchText(err({ partBatch: { replace: false }, earlier: { partly: earlier.partly } }), "import")).toBe("连接断开（或者服务器没有响应）时，正在写的那一批 key 里，有的可能已经写进去了，有的可能只写了一部分。前面写完的几批里，2 个 key 可能只写了一部分：h1、h2。h1 的原因：NOPERM this user has no permissions to run the 'pexpire' command。再导入一次时选“跳过”，只写了一部分的 key 会被当成已经导入过，不会补上；要补完整，“已存在的 key”请选“覆盖”，导入之前就有的 key 也会被覆盖。");
      // Nothing gone or in part before: as it was.
      expect(partBatchText(err({ partBatch: { replace: true }, earlier: {} }), "import")).toBe(partBatchText(err({ partBatch: { replace: true } }), "import"));
      await loadLang("en");
      cases(
        " ",
        "In the batches written before, 80 keys are no longer in the database (the old value was deleted, the new one wasn’t written): k1, k2, k3, k4, k5 and 75 more not listed. The server’s answer for k1: OOM command not allowed when used memory > 'maxmemory'. In the batches written before, 2 keys may be only partly written: h1, h2. The server’s answer for h1: NOPERM this user has no permissions to run the 'pexpire' command.",
        " Restoring the backup named above puts the keys that are gone, and those that were there before, back as they were; keys that weren’t there before stay, maybe only partly written.",
        " Their old values weren’t backed up and can’t be got back.",
        " Restoring the backup named above brings them all back.",
      );
    }));
  it("one key or many in part before the cut: what the backup named does to them reads either way", () =>
    today(async () => {
      const noperm = "NOPERM this user has no permissions to run the 'pexpire' command";
      const err = (partly: { count: number; keys: string[] }) => ({ kind: "connection", message: "broken pipe", data: { partBatch: { replace: true }, before: restoreBefore, earlier: { partly: { ...partly, reason: noperm } } } }) as const;
      const one = err({ count: 1, keys: ["h1"] });
      const many = err({ count: 7, keys: ["h1", "h2", "h3", "h4", "h5"] });
      const base = partBatchText({ ...one, data: { partBatch: { replace: true }, before: restoreBefore } }, "restore");
      expect(partBatchText(one, "restore")).toBe(`${base}前面写完的几批里，1 个 key 可能只写了一部分：h1。h1 的原因：${noperm}。恢复上面说的那份备份，没了的 key 和原来就有的 key 会回到原来的样子；原来没有的 key 还留着，可能只写了一部分。`);
      expect(partBatchText(many, "import")).toMatch(/前面写完的几批里，7 个 key 可能只写了一部分：h1、h2、h3、h4、h5，还有 2 个没有列出来。h1 的原因：NOPERM [^。]*。恢复上面说的那份备份，没了的 key 和原来就有的 key 会回到原来的样子；原来没有的 key 还留着，可能只写了一部分。$/);
      await loadLang("en");
      expect(partBatchText(one, "restore")).toMatch(/ In the batches written before, 1 key may be only partly written: h1\. The server’s answer for h1: NOPERM [^.]*\. Restoring the backup named above puts the keys that are gone, and those that were there before, back as they were; keys that weren’t there before stay, maybe only partly written\.$/);
      expect(partBatchText(many, "import")).toMatch(/ In the batches written before, 7 keys may be only partly written: h1, h2, h3, h4, h5 and 2 more not listed\. The server’s answer for h1: NOPERM [^.]*\. Restoring the backup named above puts the keys that are gone, and those that were there before, back as they were; keys that weren’t there before stay, maybe only partly written\.$/);
    }));
  it("a restore deleting the keys not in the backup, stopped while deleting them: how far it got, which backup has the old values, and the keys the writing left gone (up to 2.0.0: only the connection error)", () =>
    today(async () => {
      const oom = "OOM command not allowed when used memory > 'maxmemory'.";
      const earlier = { gone: { count: 2, keys: ["n112:h", "n112:l"], reason: oom } };
      const cut = { kind: "connection", message: "broken pipe", data: { deleteNew: { db: "db12", total: 3, deleted: 0, batch: 3, cut: true }, before: restoreBefore, earlier } } as const;
      expect(restoreErrorText(cut)).toBe("broken pipe。db12 里备份中的 key 都写过了，删备份里没有的 key 时连接断开了（或者服务器没有响应）：要删的 3 个里，删掉了 0 个，断开时正在删的 3 个可能删掉了，也可能没有。原来的值在这次恢复之前自动做的那份备份里（备份列表里 12:01:05 的“恢复之前”）：连接好了以后，在备份列表里把那份恢复一次，就能放回去。也可以再试一次；再试以后，那次的“撤销”只回到现在（断开以后）的样子，要回到恢复之前，恢复上面说的那份备份。前面写完的几批里，2 个 key 原来的已经删掉，新的没写进去，现在库里没有了：n112:h、n112:l。n112:h 的原因：OOM command not allowed when used memory > 'maxmemory'. 恢复上面说的那份备份，没了的 key 和原来就有的 key 会回到原来的样子；原来没有的 key 还留着，可能只写了一部分。");
      // Refused rather than cut (in a cluster, slots before the one refused may be deleted already),
      // databases still to go, nothing left gone: the batch said as for a cut, the backup all the same.
      const refused = { kind: "query", message: "NOPERM this user has no permissions to run the 'unlink' command", data: { deleteNew: { db: "db1", total: 1200, deleted: 500, batch: 500, cut: false, notYet: ["db2", "db3"] }, before: restoreBefore } } as const;
      expect(restoreErrorText(refused)).toBe("NOPERM this user has no permissions to run the 'unlink' command。db1 里备份中的 key 都写过了，删备份里没有的 key 时出错了：要删的 1200 个里，删掉了 500 个，出错时正在删的 500 个可能删掉了一部分，也可能一个都没删。db2、db3 还没有开始恢复。原来的值在这次恢复之前自动做的那份备份里（备份列表里 12:01:05 的“恢复之前”）：在备份列表里把那份恢复一次，就能放回去。");
      // Not an undo's.
      expect(restoreErrorText(cut, true)).toBe("broken pipe");
      await loadLang("en");
      expect(restoreErrorText(cut)).toBe("broken pipe. The keys of db12 in the backup had all been written, but the connection dropped (or the server stopped answering) while the keys not in the backup were being deleted: of the 3 to delete, 0 went, and the 3 being deleted then may or may not be gone. The old values are in the backup made automatically just before this restore (“Before restore”, 12:01:05, in the backup list): once the connection is back, restore that backup from the list to put them back. You can also try again; undoing that restore then only goes back to how things are now, after the drop: to get back to before this restore, restore the backup named above. In the batches written before, 2 keys are no longer in the database (the old value was deleted, the new one wasn’t written): n112:h, n112:l. The server’s answer for n112:h: OOM command not allowed when used memory > 'maxmemory'. Restoring the backup named above puts the keys that are gone, and those that were there before, back as they were; keys that weren’t there before stay, maybe only partly written.");
      expect(restoreErrorText(refused)).toBe("NOPERM this user has no permissions to run the 'unlink' command. The keys of db1 in the backup had all been written, but deleting the keys not in the backup failed: of the 1200 to delete, 500 went, and the 500 being deleted when it failed may be partly deleted, or not at all. Not restored yet: db2, db3. The old values are in the backup made automatically just before this restore (“Before restore”, 12:01:05, in the backup list): restore that backup from the list to put them back.");
    }));
  it("an undo stopped while deleting what the restore made, after keys weren't written back: where their values are, named to the second", () =>
    today(async () => {
      const msg = "撤销没有做完：db12:n112:m 没有删掉（broken pipe）。恢复改过的那些里，有 2 个 key 没有写回去：n112:h、n112:l。n112:h 的原因：OOM command not allowed when used memory > 'maxmemory'.";
      const e = { kind: "query", message: msg, data: { notBack: { from: restoreBefore } } } as const;
      expect(restoreErrorText(e, true)).toBe(`${msg} 没有写回去的那些，恢复之前的值在备份列表里 12:01:05 的“恢复之前”里：先解决原因（比如账号的权限、内存上限），再把那份恢复一次。`);
      // Everything written back: the message as it was.
      expect(restoreErrorText({ kind: "query", message: "撤销没有做完：db12:n112:m 没有删掉（broken pipe）。恢复改过的那些已经回到恢复之前的样子。" }, true)).toBe("撤销没有做完：db12:n112:m 没有删掉（broken pipe）。恢复改过的那些已经回到恢复之前的样子。");
      await loadLang("en");
      const en = "The undo stopped part way: db12:n112:m wasn’t deleted (broken pipe). Of what the restore had changed, 2 keys weren’t written back: n112:h, n112:l. The server’s answer for n112:h: OOM command not allowed when used memory > 'maxmemory'.";
      expect(restoreErrorText({ ...e, message: en }, true)).toBe(`${en} For the keys not written back, the values from before the restore are in “Before restore” of 12:01:05 in the backup list: fix the cause first (such as the account’s permissions or the memory limit), then restore that backup again.`);
    }));
  // A backup whose statement named no table (a dropped database, a Redis import, an AI tool's
  // write) used to read "some tables" in the list, so a dropped database's backup couldn't be told
  // from another; it is named by the tables it holds, the first three.
  it("names a backup without target names by the tables it holds (up to 2.0.0: some tables)", async () => {
    const e = (kind: string, op: string, dbs: string[], client: string | null = null, schema: string | null = null) =>
      ({ kind, source: { type: "beforeChange", op, targets: [], statement: null, client }, tables: dbs.map((name) => ({ schema, name, rows: 1, structureOnly: false, partial: false })) }) as unknown as Entry;
    expect(sourceText(e("redis", "import", ["db11"]))).toBe("导入覆盖 db11 之前");
    expect(sourceText(e("redis", "agent", ["db0", "db3"], "Claude"))).toBe("Claude 执行写操作之前（db0、db3）");
    // Key names, when there are some, as before.
    expect(sourceText({ ...e("redis", "redisWrite", ["db0"]), source: { type: "beforeChange", op: "redisWrite", targets: ["user:1"], statement: null, client: null } } as unknown as Entry)).toBe("修改 key user:1 之前");
    expect(sourceText(e("mysql", "import", ["orders"]))).toBe("导入覆盖 orders 之前");
    // A dropped database: its tables, the first three; more than three end in "…".
    const dropped = e("mariadb", "dropTable", ["plain_t", "history_t", "orders", "notes_t"]);
    expect(sourceText(dropped)).toBe(tr("backup.opDropTable", { what: "plain_t、history_t、orders…" }));
    expect(sourceText(e("mariadb", "dropTable", ["plain_t"]))).toBe(tr("backup.opDropTable", { what: "plain_t" }));
    // PostgreSQL: a schema other than public is named.
    expect(sourceText(e("postgres", "dropTable", ["a", "b"], null, "sales"))).toBe(tr("backup.opDropTable", { what: "sales.a、sales.b" }));
    expect(sourceText(e("postgres", "dropTable", ["a"], null, "public"))).toBe(tr("backup.opDropTable", { what: "a" }));
    // The AI tool's and an SQL file's titles likewise.
    expect(sourceText(e("mysql", "agent", ["a", "b"], "Claude"))).toBe(tr("backup.sourceAgent", { client: "Claude", what: "a、b" }));
    expect(sourceText({ ...e("mysql", "sqlFile", ["a"]), source: { type: "beforeChange", op: "sqlFile", targets: [], statement: "drop.sql", client: null } } as unknown as Entry)).toBe(tr("backup.opSqlFile", { file: "drop.sql", what: "a" }));
    // A backup holding no table: "some tables", as before.
    expect(sourceText(e("mysql", "dropTable", []))).toBe(tr("backup.opDropTable", { what: "几张表" }));
    await loadLang("en");
    expect(sourceText(e("redis", "import", ["db11"]))).toBe("Before importing into db11");
    expect(sourceText(e("redis", "agent", ["db0", "db3"], "Claude"))).toBe("Before Claude changed db0, db3");
    expect(sourceText(e("mongodb", "import", ["orders"]))).toBe("Before importing into orders");
    expect(sourceText(dropped)).toBe("Before dropping plain_t, history_t, orders…");
    expect(sourceText(e("mysql", "dropTable", []))).toBe("Before dropping some tables");
    await loadLang("zh");
  });
});

describe("what foreign keys take along (1.15.0)", () => {
  const t = (name: string, cascade: boolean, reached: BackupPlan["tables"][number]["reached"]) => ({ schema: null, name, bytes: null, rows: null, structureOnly: false, cascade, reached });
  const rows = (tables: BackupPlan["tables"], extra: Partial<BackupPlan> = {}) => plan({ mode: "rows", tables, ...extra });

  it("names the tables and rows, backed up with the rest", () => {
    const p = rows([
      t("orders", false, { deletes: true, updates: false, deleted: 2, updated: 0 }),
      t("items", true, { deletes: true, updates: true, deleted: 3, updated: 0 }),
      t("logs", true, { deletes: false, updates: true, deleted: 0, updated: 1 }),
    ]);
    const text = "还会连带删掉 orders 表里别的 2 行、删掉 items 表里 3 行、改动 logs 表里 1 行，一起备份";
    expect(cascadeText(p)).toBe(text);
    expect(planLines([p])).toEqual([
      { text: "改之前会先备份 orders、items、logs 里要改的行", tone: "ok" },
      { text, tone: "warn" },
    ]);
    expect(savePlanLines([p, p])).toEqual({ along: [text], asks: [] });
  });
  it("nothing reached, or counted and none: nothing said", () => {
    expect(cascadeText(rows([t("orders", false, null)]))).toBeNull();
    expect(cascadeText(rows([t("orders", false, { deletes: true, updates: true, deleted: 0, updated: 0 })]))).toBeNull();
    expect(cascadeText(null)).toBeNull();
  });
  it("not counted is said without a number; not backed up as it is, no promise", () => {
    const p = rows([t("items", true, { deletes: true, updates: false, deleted: null, updated: null })]);
    expect(cascadeText(p)).toBe("还会连带删掉 items 表里的行（没数出几行），一起备份");
    const big = { ...p, tooBig: true, needsDecision: true, totalBytes: 300 * 1024 * 1024 };
    expect(cascadeText(big)).toBe("还会连带删掉 items 表里的行（没数出几行）");
    expect(planLine(big)).toMatchObject({ tone: "warn", asks: true });
    expect(planLine(big)?.text).toMatch(/^items 里要改的行有 300.0 MB，超过改之前备份的上限 .*，执行时会问你怎么办$/);
  });
  it("rows this account can't see: says so and that it will ask", () => {
    const p = rows([], { mode: "unknown", needsDecision: true, why: { why: "cascadeHidden", table: "public.items" } });
    expect(savePlanLines([p]).asks.map((l) => l.text)).toEqual(["外键会连带改到 public.items，但这个账号看不全里面的行，备份会不完整，所以没有自动备份"]);
    expect(whyText(p.why)).toContain("看不全里面的行");
  });
  it("a trigger may change other rows of the same table too: said when only rows are backed up", () => {
    const p = rows([t("orders", false, null)], { notes: [{ type: "trigger", table: "orders" }] });
    expect(planLines([p]).map((l) => l.text)).toContain("orders 上有触发器：触发器改到的别的表、同一张表里别的行，都不在备份里");
  });
});

describe("what the confirmation says", () => {
  const t = (name: string, extra: Partial<BackupPlan["tables"][number]> = {}) => ({ schema: null, name, bytes: null, rows: null, structureOnly: false, cascade: true, reached: null, ...extra });
  it("the number after the list is all of them", async () => {
    const p = plan({ mode: "rows", tables: ["a", "b", "c", "d", "e"].map((n) => t(n)) });
    expect(planLine(p)?.text).toBe("改之前会先备份 a、b、c 等 5 张表 里要改的行");
    await loadLang("en");
    expect(planLine(p)?.text).toBe("Backs up the rows of a, b, c and more (5 tables in all) it changes first");
    await loadLang("zh");
  });
  it("a child without a key is said to be taken whole, the others by their rows", () => {
    const p = plan({ mode: "rows", tables: [t("orders", { cascade: false }), t("lines", { whole: true, reached: { deletes: true, updates: false, deleted: 2, updated: 0 } })] });
    expect(planLines([p]).map((l) => l.text)).toEqual(["改之前会先备份 orders 里要改的行", "还会连带删掉 lines 表里 2 行，一起备份", "lines 没有主键，会整表备份"]);
    expect(savePlanLines([p]).along).toEqual(["还会连带删掉 lines 表里 2 行，一起备份", "lines 没有主键，会整表备份"]);
  });
  it("a named table isn't called unknown, and what to do is said", () => {
    const p = (why: BackupPlan["why"]) => plan({ mode: "unknown", needsDecision: true, tables: [], why });
    const other = { why: "otherDatabase", table: "visits", database: "crm", linked: true } as const;
    expect(planLines([p(other)])).toEqual([{ text: "连带的表 visits 在另一个库 crm，这次的自动备份不包括它", tone: "warn", asks: true, cantBackUp: true }]);
    expect(savePlanLines([p(other)]).asks).toHaveLength(1);
    expect(whyText({ ...other, linked: false })).toBe("visits 在另一个库 crm，这次的自动备份不包括它");
    expect(whyHint(other)).toContain("crm");
    // Both databases are named, or only the other one would have a backup.
    expect(whyHint(other, [{ name: "shop", current: true }, { name: "crm", current: false }])).toContain("先给当前库 shop 和 crm 各拍一份快照，再回来执行");
    expect(whyHint(other, [{ name: "crm", current: false }, { name: "old", current: false }])).toContain("先给库 crm 和 old 各拍一份快照");
    const main = { name: "main", current: true, file: "/data/shop.db" };
    const aux = { name: "aux", current: false, file: "/data/crm.db" };
    const temp = { name: "temp", current: false, file: "" };
    expect(whyHint(other, [main, aux])).toMatch(/当前库 shop\.db 拍一份快照.*附加的文件 \/data\/crm\.db 新建连接/);
    expect(whyHint(other, [aux])).not.toContain("当前库");
    expect(whyHint(other, [main, temp])).toMatch(/当前库 shop\.db 留一份备份[\s\S]*temp 不在文件里.*没办法备份/);
    expect(whyHint(other, [temp])).toBe("还没有执行。\ntemp 不在文件里（临时的或内存里的），没办法备份：接着执行的话，那里的数据改错了找不回来。");
    expect(whyHint({ why: "cascadeHidden", table: "x" })).toContain("换一个能看到全部行的账号");
    expect(whyHint({ why: "rowsHidden", table: "x" })).toContain("BYPASSRLS");
    expect(whyText({ why: "rowsHidden", table: "public.x" })).toBe("这条语句会动到 public.x 的所有行，但这个账号看不全里面的行（行级权限），备份会不完整，所以没有自动备份");
    expect(whyText({ why: "moreRows", backed: 2, changed: 3 })).toContain("备份里有 2 行，执行时却改了 3 行");
    expect(whyHint({ why: "unreadable" })).toBeNull();
    expect(planLine(p({ why: "unreadable" }))?.text).toBe("看不出会改哪些表，这次没有自动备份");
  });
  it("what a foreign key does, in words", () => {
    const say = (action: string) => cascadeRowText({ table: "visits", rows: 2, action });
    expect([say("cascade"), say("setNull"), say("restrict")]).toEqual(["visits 的 2 行一起删掉", "visits 的 2 行，指向它们的外键列改成空", "visits 的 2 行还指着它们，数据库会拦住，整个不会执行"]);
    const some = (action: string) => cascadeRowText({ table: "visits", rows: null, action });
    for (const a of ["cascade", "setNull", "restrict"]) expect(some(a)).toContain("没数出来");
  });
  it("the rows that go are counted like the backend does", () => {
    const row = (id: string, extra: Record<string, unknown>) => ({ id, selected: true, partial: null, exists: true, structureOnly: false, method: "merge", countedAll: true, newRows: 2, ...extra });
    const p = { tables: [row("a", {}), row("b", { replacesAll: true, newRows: 3 }), row("c", { partial: "x = 1", newRows: 9 }), row("d", { selected: false }), row("e", { replacesAll: true, newRows: null, countedAll: false })] } as unknown as Preview;
    expect(rowsLost(p, false)).toEqual({ rows: 3, uncounted: ["e"] });
    expect(rowsLost(p, true)).toEqual({ rows: 5, uncounted: ["e"] });
  });
});

describe("confirmation, list and error texts (zh)", () => {
  it("the confirmation says other tables a trigger or rule changes aren't backed up", () => {
    const lines = planLines([plan({ notes: [{ type: "trigger", table: "orders" }, { type: "rule", table: "orders" }] })]);
    expect(lines.map((l) => l.text)).toEqual([
      "改之前会先备份 orders（1.2 MB）",
      "orders 上有触发器：触发器改到的别的表不在备份里",
      "orders 上有规则（RULE）：规则改到的别的表不在备份里",
    ]);
    expect(lines[1]?.tone).toBe("warn");
    // Nothing backed up: no note.
    expect(planLines([plan({ mode: "unknown", tables: [], notes: [{ type: "trigger", table: "orders" }] })])).toHaveLength(1);
  });
  it("the list says a change was rolled back or may not have run", () => {
    expect(outcomeText({ outcome: "rolledBack" } as Entry)).toBe("这次改动被回滚了，数据没有变");
    expect(outcomeText({ outcome: "uncertain" } as Entry)).toBe("不确定这次改动生效了多少：可能没有生效，可能只改了一部分，也可能改到的比备份里的还多（执行时出错或被停下，提交时出错，中途断线，表不支持回滚，或者事务还没结束应用就退出了）");
    expect(outcomeText({ outcome: "pending" } as Entry)).toBe("所在的事务还没结束（还没提交）");
    expect(outcomeText({} as Entry)).toBeNull();
  });
  it("statements whose tables couldn't be told get a sentence with their times", () => {
    expect(unknownOwnSentence(report, NOW)).toBeNull();
    const r = { ...report, unknownOwn: [NOW - 3_600_000, NOW - 3_590_000] };
    expect(unknownOwnSentence(r, NOW)).toBe("这段时间你在 DBCubby 里运行过看不出会改哪些表的语句（今天 09:00）");
  });
  it("a snapshot's error code is shown in words", () => {
    expect(errorCodeText("BACKUP_DISK_FULL")).toBe("磁盘空间不够");
    expect(errorCodeText("WEIRD")).toBe("出错了（WEIRD）");
  });
  it("PG net: BACKUP_NOT_COVERED asks, then runs again with the tables to cover", async () => {
    const calls: (string[] | null)[] = [];
    const run = backed(async (_choice, cover) => {
      calls.push(cover);
      if (!cover) throw { kind: "query", message: "x", code: "BACKUP_NOT_COVERED", data: { tables: ["public.audit"] } };
      return "ok";
    });
    await vi.waitFor(() => expect(useBackupAsk.getState().current?.error.code).toBe("BACKUP_NOT_COVERED"));
    useBackupAsk.getState().current?.resolve("auto");
    await expect(run).resolves.toBe("ok");
    expect(calls).toEqual([null, ["public.audit"]]);
  });
  it("a dropped database's lost objects: \"run anyway\", then the size is asked about once more", async () => {
    const lost = [{ what: "systemVersioned", names: ["shop.vt"] }];
    const choices: (string | null)[] = [];
    const run = backed(async (choice) => {
      choices.push(choice);
      if (choice === null) throw { kind: "query", message: "x", code: "BACKUP_DECISION", data: { backupPlan: plan({ op: "query", notBackedUp: lost }) } };
      if (choice === "acceptLost") throw { kind: "query", message: "x", code: "BACKUP_DECISION", data: { backupPlan: plan({ op: "query", tooBig: true, needsDecision: true }) } };
      return "ok";
    });
    await vi.waitFor(() => expect(useBackupAsk.getState().current).not.toBeNull());
    expect(planOf(useBackupAsk.getState().current!.error)?.notBackedUp).toEqual(lost);
    useBackupAsk.getState().current?.resolve("acceptLost");
    useBackupAsk.setState({ current: null });
    await vi.waitFor(() => expect(useBackupAsk.getState().current).not.toBeNull());
    expect(planOf(useBackupAsk.getState().current!.error)?.tooBig).toBe(true);
    useBackupAsk.getState().current?.resolve("skip");
    useBackupAsk.setState({ current: null });
    await expect(run).resolves.toBe("ok");
    expect(choices).toEqual([null, "acceptLost", "skip"]);
  });
  it("a choice refused again isn't asked about a third time", async () => {
    let n = 0;
    const run = backed(async () => {
      n++;
      throw { kind: "query", message: "x", code: "BACKUP_DECISION", data: { backupPlan: plan({ op: "query", tooBig: true, needsDecision: true }) } };
    });
    for (const answer of ["acceptLost", "skip"] as const) {
      await vi.waitFor(() => expect(useBackupAsk.getState().current).not.toBeNull());
      useBackupAsk.getState().current?.resolve(answer);
      useBackupAsk.setState({ current: null });
    }
    await expect(run).rejects.toMatchObject({ code: "BACKUP_DECISION" });
    expect(n).toBe(3);
  });
  it("PG net: cancelling leaves the statement not run", async () => {
    const run = backed(async () => {
      throw { kind: "query", message: "x", code: "BACKUP_NOT_COVERED", data: { tables: ["public.audit"] } };
    });
    await vi.waitFor(() => expect(useBackupAsk.getState().current).not.toBeNull());
    useBackupAsk.getState().current?.resolve(null);
    useBackupAsk.setState({ current: null });
    await expect(run).rejects.toMatchObject({ code: "BACKUP_NOT_RUN" });
  });
});

describe("several statements (zh)", () => {
  it("names transaction control and a search path among several statements", () => {
    expect(whyText({ why: "transaction", keyword: "commit" })).toBe("中间有 commit，脚本会自己提交，包不进一个事务里，备份保证不了");
    expect(whyText({ why: "nameContext", keyword: "set search_path" })).toContain("set search_path 改变了后面语句里的表名");
  });
});

describe("dropping another PostgreSQL database (zh)", () => {
  it("says the whole database goes and can't be backed up from here, not \"can't tell which tables\"", () => {
    const p = plan({ mode: "unknown", tables: [], needsDecision: true, why: { why: "dropDatabase", name: "b" } });
    expect(planLine(p)).toEqual({ text: "这会删掉整个数据库 b：DBCubby 连着的是另一个库，备份不了它，删了找不回来", tone: "warn", asks: true, cantBackUp: true });
    expect(decisionText(p)).toEqual({ message: "这会删掉整个数据库 b：DBCubby 连着的是另一个库，备份不了它，删了找不回来", hint: "想留一份，先连上它，在每个 schema 上点右键 ›“转储 schema…”导出，再执行。" });
  });
});

// A dropped PostgreSQL schema or MySQL / MariaDB database: its tables are backed up, what it
// holds besides them isn't. Said when the drop is backed up at all; PostgreSQL also names the
// sequences that belong to no column, MySQL / MariaDB the events.
describe("what a dropped schema or database holds besides its tables", () => {
  afterAll(async () => {
    await loadLang("zh");
  });
  const dropped = plan({ op: "query" });
  it("zh", () => {
    expect(routinesLine(dropped, "postgres")).toEqual({ text: "里面要是有函数、存储过程、类型、外部表、不属于哪一列的序列，或者不读这些表的视图、物化视图，它们不在备份里，删了找不回来", tone: "warn", lost: true });
    expect(routinesLine(dropped, "mysql")).toEqual({ text: "里面要是有函数、存储过程、事件，它们的定义不在备份里，删了找不回来；视图的定义也不一定都在（MariaDB 和 MySQL 5.7 上都不在）", tone: "warn", lost: true });
    // Asked about first (too many tables elsewhere to find them all): backed up all the same
    // if you choose to, so said too.
    const asked = plan({ mode: "unknown", needsDecision: true, why: { why: "dependents", what: "s" } });
    expect(routinesLine(asked, "postgres")?.lost).toBe(true);
    // Not backed up at all, nothing to back up, or another PostgreSQL database (none of it can
    // be backed up from here): not said.
    for (const p of [plan({ enabled: false }), plan({ mode: "none", tables: [] }), plan({ mode: "unknown", needsDecision: true, why: { why: "dropDatabase", name: "b" } })]) {
      expect(routinesLine(p, "postgres")).toBeNull();
    }
    expect(routinesLine(dropped, "sqlite")).toBeNull();
  });
  it("en", async () => {
    await loadLang("en");
    expect(routinesLine(dropped, "postgres")?.text).toBe("If it has functions, procedures, types, foreign tables, sequences that belong to no column, or views and materialized views that don’t read its tables, they aren’t in the backup and are gone for good");
    expect(routinesLine(dropped, "mysql")?.text).toBe("If it has functions, procedures or events, their definitions aren’t in the backup and are gone for good. View definitions may be missing too (on MariaDB and MySQL 5.7, all of them are)");
    // Dropping another PostgreSQL database: its schemas are dumped one by one.
    expect(whyHint({ why: "dropDatabase", name: "b" })).toBe("To keep a copy, connect to it, right-click each of its schemas and choose Dump Schema…, then run this.");
  });
});

describe("MariaDB DELETE HISTORY and blocks (zh)", () => {
  it("says the history isn't backed up, not that the table can't be found", () => {
    const p = plan({ mode: "unknown", tables: [], needsDecision: true, why: { why: "history", table: "h" } });
    expect(planLine(p)).toEqual({ text: "这会删掉 h 的历史行：历史没有备份，删了找不回来", tone: "warn", asks: true, cantBackUp: true });
    expect(decisionText(p)).toEqual({ message: "这会删掉 h 的历史行：历史没有备份，删了找不回来", hint: "当前的行不受影响；要留一份历史，先用 FOR SYSTEM_TIME ALL 把它查出来另存。" });
  });
  it("a block run outside a program reads like CALL", () => {
    const p = plan({ mode: "unknown", tables: [], needsDecision: true, why: { why: "program", keyword: "begin not atomic" } });
    expect(decisionText(p)).toEqual({ message: "看不出会改哪些表，这次没有自动备份。", hint: "里面有 begin not atomic，看不出会改哪些表" });
  });
});

describe("MariaDB objects no backup holds (zh)", () => {
  const lost = [
    { what: "systemVersioned", names: ["vt", "vx"] },
    { what: "sequence", names: ["s1"] },
  ];
  it("a dropped database's are named in every confirmation, without the promise of a full backup", () => {
    const p = plan({ op: "query", tables: [{ schema: null, name: "plain", bytes: 16384, rows: 2, structureOnly: false }] as BackupPlan["tables"], notBackedUp: lost });
    expect(lostLine(p)).toEqual({ text: "系统版本表 vt、vx、序列 s1 不会备份，删了找不回来", tone: "warn", lost: true });
    expect(planLines([p]).map((l) => l.text)).toEqual(["改之前会先备份 plain（1.2 MB）", "系统版本表 vt、vx、序列 s1 不会备份，删了找不回来"]);
    expect(decisionText(p)).toEqual({ message: "系统版本表 vt、vx、序列 s1 不会备份，删了找不回来", hint: "仍然执行时，其余的表照旧先备份。要留住系统版本表，可以先用“转储数据库”导出（导出的是当前的行）；序列 DBCubby 还不会导出。" });
    // None, or backups before changes off: nothing more said.
    expect(lostLine(plan({ op: "query" }))).toBeNull();
    expect(lostLine(plan({ op: "query", enabled: false, notBackedUp: lost }))).toBeNull();
  });
  it("a snapshot says what it didn't back up, and how to keep the system-versioned tables", () => {
    expect(notBackedUpNotes({ notBackedUp: lost })).toEqual([
      "这份快照里没有系统版本表 vt、vx：DBCubby 还不会备份系统版本表，可以用“转储数据库”把它们导出（导出的是当前的行）。",
      "这份快照里没有序列 s1：DBCubby 还不会备份序列。",
    ]);
    expect(leftOutNotes({ tables: [], notBackedUp: [lost[1]] })).toEqual(["这份快照里没有序列 s1：DBCubby 还不会备份序列。"]);
    // Older backups, and databases without them.
    expect(notBackedUpNotes({})).toEqual([]);
    expect(leftOutNotes({ tables: [] })).toEqual([]);
  });
  it("a change to one says what it is, not \"a view\"", () => {
    expect(whyText({ why: "versioned", table: "vt" })).toBe("vt 是系统版本表，DBCubby 还不会自动备份它");
    expect(whyHint({ why: "versioned", table: "vt" })).toBe("要留底，可以先用“转储数据库”把它导出（导出的是当前的行，没有历史），再执行。");
    expect(whyText({ why: "sequence", name: "s1" })).toBe("s1 是序列，DBCubby 还不会自动备份它");
    expect(decisionText(plan({ mode: "unknown", tables: [], needsDecision: true, why: { why: "sequence", name: "s1" } })).message).toBe("s1 是序列，DBCubby 还不会自动备份它");
  });
});

describe("backup texts (en)", () => {
  afterAll(async () => {
    await loadLang("zh");
  });
  it("words them in English", async () => {
    await loadLang("en");
    expect(planLine(plan({}))?.text).not.toMatch(/[一-鿿]/);
    const s = driftSentence(report, NOW);
    expect(s).not.toMatch(/[一-鿿]/);
    expect(s).toContain("phone");
    expect(s).toContain("1,203");
    // Plain wording.
    expect(unknownOwnSentence({ ...report, unknownOwn: [NOW - 3_600_000] }, NOW)).toMatch(/^During this time you ran statements in DBCubby whose target tables couldn’t be determined \(/);
    const dropped = plan({ op: "query", notBackedUp: [{ what: "systemVersioned", names: ["vt"] }, { what: "sequence", names: ["s1", "s2"] }] });
    expect(lostLine(dropped)?.text).toBe("Not backed up, so gone for good once dropped (system-versioned tables: vt; sequences: s1, s2)");
    expect(notBackedUpNotes(dropped)).toEqual([
      "Not in this snapshot, system-versioned tables: vt. DBCubby can’t back them up yet; Dump Database exports them (their current rows).",
      "Not in this snapshot, sequences: s1, s2. DBCubby can’t back up sequences yet.",
    ]);
    expect(whyText({ why: "versioned", table: "vt" })).toBe("vt is a system-versioned table, which DBCubby can’t back up automatically yet");
  });
});

// Many sequences: the count after the first few doesn't call them tables (tables still are).
describe("a long list of sequences", () => {
  afterAll(async () => {
    await loadLang("zh");
  });
  const seqs = Array.from({ length: 20 }, (_, i) => `s${i + 1}`);
  const many = plan({ op: "query", notBackedUp: [{ what: "systemVersioned", names: seqs.map((s) => `v${s}`) }, { what: "sequence", names: seqs }] });
  it("zh: 等 20 个, the system-versioned tables 等 20 张表", async () => {
    await loadLang("zh");
    expect(lostLine(many)?.text).toBe("系统版本表 vs1、vs2、vs3、vs4、vs5、vs6 等 20 张表、序列 s1、s2、s3、s4、s5、s6 等 20 个 不会备份，删了找不回来");
    expect(notBackedUpNotes(many)[1]).toBe("这份快照里没有序列 s1、s2、s3、s4、s5、s6 等 20 个：DBCubby 还不会备份序列。");
    expect(notBackedUpNotes(many)[0]).toContain("等 20 张表");
    expect(namesText(seqs, 3, true)).toBe("s1、s2、s3 等 20 个");
    expect(namesText(seqs)).toBe("s1、s2、s3 等 20 张表");
    expect(namesText(seqs.slice(0, 3), 3, true)).toBe("s1、s2、s3");
  });
  it("en: and more (20 in all)", async () => {
    await loadLang("en");
    expect(notBackedUpNotes(many)[1]).toBe("Not in this snapshot, sequences: s1, s2, s3, s4, s5, s6 and more (20 in all). DBCubby can’t back up sequences yet.");
    expect(lostLine(many)?.text).toContain("sequences: s1, s2, s3, s4, s5, s6 and more (20 in all)");
    expect(lostLine(many)?.text).toContain("vs6 and more (20 tables in all)");
  });
});

describe("restore preview notes by kind", () => {
  it("Mongo and Redis say how they restore, not MySQL's transaction note, and take no table locks", async () => {
    await loadLang("en");
    expect(atomicNote("postgres", true)).toMatch(/one transaction/);
    expect(atomicNote("mysql", false)).toMatch(/^MySQL/);
    expect(atomicNote("redis", false)).toMatch(/^Redis keys are written back in batches/);
    expect(atomicNote("mongodb", false)).toMatch(/temporary collection/);
    for (const k of ["redis", "mongodb"] as const) expect(atomicNote(k, false)).not.toMatch(/MySQL/);
    expect(locksTables("postgres")).toBe(true);
    expect(locksTables("mysql")).toBe(true);
    expect(locksTables("sqlite")).toBe(true);
    expect(locksTables("redis")).toBe(false);
    expect(locksTables("mongodb")).toBe(false);
  });
});

describe("a swap the clean-up couldn't finish", () => {
  const u: Unfinished = {
    database: "dbclient",
    table: "orders",
    leftover: "__dbc_old_0123456789",
    problems: [
      { what: "foreignKey", name: "items.items_fk", error: "Cannot add or update a child row" },
      { what: "keptOld", name: "__dbc_old_0123456789", error: "" },
    ],
  };
  afterAll(async () => {
    await loadLang("zh");
  });
  it("says what is missing on which table, in both languages", async () => {
    await loadLang("zh");
    expect(unfinishedLines(u)).toEqual([
      "外键 items.items_fk 没能重新指向 orders：Cannot add or update a child row",
      "旧表 __dbc_old_0123456789 先留着（里面是换表前的数据），上面几项补好以后会删掉",
    ]);
    await loadLang("en");
    const en = unfinishedLines(u);
    expect(en.join(" ")).not.toMatch(/[一-鿿]/);
    expect(en[0]).toContain("items.items_fk");
    expect(en[0]).toContain("orders");
  });
  it("stopped between the renames and the name taken, both tables kept", async () => {
    const taken: Unfinished = {
      ...u,
      problems: [
        { what: "nameTaken", name: "__dbc_old_0123456789", error: "" },
        { what: "keptTemp", name: "__dbc_restore_0123456789", error: "" },
      ],
    };
    await loadLang("zh");
    expect(unfinishedLines(taken)).toEqual([
      "原来的表现在叫 __dbc_old_0123456789（换表停在了两步改名中间），orders 这个名字又被另一张表占了，所以哪张都没动。想要回原来的表，把现在叫 orders 的那张改名或删掉，再点“再检查一次”",
      "从备份恢复出来的那份也留着，在 __dbc_restore_0123456789",
    ]);
    await loadLang("en");
    const en = unfinishedLines(taken);
    expect(en.join(" ")).not.toMatch(/[一-鿿]/);
    expect(en[0]).toContain("__dbc_old_0123456789");
    expect(en[0]).toContain("orders");
    expect(en[1]).toContain("__dbc_restore_0123456789");
  });
  it("the restored copy gone, so whose the name is can't be told: the old table kept, said", async () => {
    const gone: Unfinished = {
      ...u,
      problems: [
        { what: "nameTaken", name: "__dbc_old_0123456789", error: "" },
        { what: "tempGone", name: "__dbc_old_0123456789", error: "" },
      ],
    };
    await loadLang("zh");
    const zh = unfinishedLines(gone);
    // The first line doesn't say another table took the name, nor tell to rename or drop the
    // one under it (it may be the restored one). It says the name is in use, the reason neither
    // was touched.
    expect(zh[0]).toBe("原来的表现在叫 __dbc_old_0123456789（换表停在了两步改名中间）。orders 这个名字已经有表在用，可能就是恢复结果，所以哪张都没动，先看清楚再决定");
    expect(zh[0]).not.toContain("另一张表占了");
    expect(zh[0]).not.toContain("删掉");
    expect(zh[1]).toBe(
      "从备份恢复出来的那份已经不在了：现在叫 orders 的那张可能就是它（换表做完了，只是没来得及记下），也可能是别的表，看不出来。如果它就是你要的，可以自己删掉 __dbc_old_0123456789（它上面的触发器、指向它的外键要自己补到 orders 上），再点“再检查一次”",
    );
    await loadLang("en");
    const en = unfinishedLines(gone);
    expect(en.join(" ")).not.toMatch(/[一-鿿]/);
    expect(en[0]).toBe(
      "The original table is now called __dbc_old_0123456789 (the swap stopped between its two renames). The name orders is in use by a table that may be the restored one, so neither was touched: look at it before deciding",
    );
    expect(en[0]).not.toMatch(/another table|rename or drop/);
    expect(en[1]).toContain("__dbc_old_0123456789");
    expect(en[1]).toContain("orders");
    expect(en[1]).toContain("can’t be told");
  });
  it("on another server than the connection's: only that, and no hint about fixing it here", async () => {
    const away: Unfinished = { ...u, elsewhere: { from: "shop · db1:3306", to: "shop · db2:3306" } };
    await loadLang("zh");
    expect(unfinishedLines(away)).toEqual(["上次恢复是在 shop · db1:3306 上做的，没有做完；这个连接现在指向 shop · db2:3306。把连接改回去，再点“再检查一次”"]);
    expect(unfinishedHint([away])).toBe("");
    expect(unfinishedHint([away, u])).toBe(unfinishedHint([u]));
    await loadLang("en");
    expect(unfinishedLines(away)).toEqual(["The last restore ran on shop · db1:3306 and didn’t finish. This connection now leads to shop · db2:3306. Change the connection back, then choose Check Again"]);
  });
});

describe("a trigger that can't be created; a swap finished at start", () => {
  afterAll(async () => {
    await loadLang("zh");
  });
  const trig: Unfinished = {
    database: "dbclient",
    table: "orders",
    leftover: "__dbc_old_0123456789",
    problems: [
      { what: "trigger", name: "orders_upd", error: "You do not have the SUPER privilege", sql: "CREATE TRIGGER orders_upd BEFORE UPDATE ON orders FOR EACH ROW SET NEW.a = 1" },
      { what: "keptOld", name: "__dbc_old_0123456789", error: "" },
    ],
  };
  const fkOnly: Unfinished = { ...trig, problems: [{ what: "foreignKey", name: "items.items_fk", error: "x" }] };
  it("the hint names the account's rights when a trigger is missing", async () => {
    await loadLang("zh");
    expect(unfinishedHint([trig])).toContain("给账号建触发器的权限，或者换一个有权限的账号，然后点“再检查一次”");
    expect(unfinishedHint([trig])).toContain("在 DBCubby 里打开这个库执行");
    expect(unfinishedHint([fkOnly])).toContain("手动处理以后");
    await loadLang("en");
    expect(unfinishedHint([trig])).toContain("right to create triggers");
    expect(unfinishedHint([trig])).not.toMatch(/[一-鿿]/);
  });
  it("says what the start put back, in both languages", async () => {
    await loadLang("zh");
    const r = { database: "dbclient", table: "orders", triggers: ["orders_upd"], fks: ["items.items_fk", "lines.lines_fk"], atMs: 0 };
    expect(repairedLine(r)).toBe("上次恢复 dbclient.orders 没做完，启动时已经补好：建回了触发器 orders_upd，外键改回了 items.items_fk、lines.lines_fk");
    expect(repairedLine({ ...r, triggers: [], fks: [] })).toBe("上次恢复 dbclient.orders 没做完，启动时已经补好");
    await loadLang("en");
    const en = repairedLine(r);
    expect(en).not.toMatch(/[一-鿿]/);
    expect(en).toContain("orders_upd");
    expect(en).toContain("items.items_fk, lines.lines_fk");
  });
});

describe("the preview says the restore may wait for another connection", () => {
  afterAll(async () => {
    await loadLang("zh");
  });
  it("in both languages, production or not", async () => {
    const { tr } = await import("@/i18n");
    await loadLang("zh");
    for (const k of ["backup.lockNote", "backup.lockNoteProd"] as const) expect(tr(k, { time: "1 秒" })).toContain("最多等 10 秒");
    await loadLang("en");
    for (const k of ["backup.lockNote", "backup.lockNoteProd"] as const) expect(tr(k, { time: "1 second" })).toContain("up to 10 seconds");
  });
});

describe("the preview title's separators", () => {
  it("no extra space after a full-width closing bracket", () => {
    expect(dotJoin(["12-13 10:00", "执行 a.sql 之前（public.customers）", "结构和数据"])).toBe("12-13 10:00 · 执行 a.sql 之前（public.customers）· 结构和数据");
    expect(dotJoin(["Dec 13 10:00", "Before running a.sql (public.customers)", "Structure and data"])).toBe("Dec 13 10:00 · Before running a.sql (public.customers) · Structure and data");
  });
});

describe("the progress panel's unit follows the count", () => {
  afterAll(async () => {
    await loadLang("zh");
  });
  it("1 statement, 2 statements; 条语句 either way", async () => {
    const { tr } = await import("@/i18n");
    await loadLang("en");
    expect(tr("transfer.statementsCount", { count: 1 })).toBe("statement");
    expect(tr("transfer.statementsCount", { count: 3 })).toBe("statements");
    expect(tr("transfer.rowsCount", { count: 1 })).toBe("row");
    await loadLang("zh");
    expect(tr("transfer.statementsCount", { count: 1 })).toBe("条语句");
    expect(tr("transfer.rowsCount", { count: 5 })).toBe("行");
  });
});

describe("backup page table filter (1.17.0)", () => {
  const t = (name: string, schema: string | null = null) => ({ schema, name, rows: 1, structureOnly: false, partial: false });
  it("MySQL: a same-named table of another database isn't listed", () => {
    const shop = { kind: "mysql" as const, database: "shop", tables: [t("orders")] };
    const crm = { kind: "mysql" as const, database: "crm", tables: [t("orders")] };
    const f = { database: "shop", schema: null, name: "orders" };
    expect(hasFilterTable(shop, f)).toBe(true);
    expect(hasFilterTable(crm, f)).toBe(false);
    // macOS / Windows servers fold database names.
    expect(hasFilterTable({ ...shop, database: "Shop" }, f)).toBe(true);
    // A filter without a database (opened by older code) matches any, as before.
    expect(hasFilterTable(crm, { schema: null, name: "orders" })).toBe(true);
    expect(filterText(f, "mysql")).toBe("shop.orders");
  });
  it("PostgreSQL: database and schema both count", () => {
    const e = { kind: "postgres" as const, database: "app", tables: [t("orders", "public")] };
    expect(hasFilterTable(e, { database: "app", schema: "public", name: "orders" })).toBe(true);
    expect(hasFilterTable(e, { database: "App", schema: "public", name: "orders" })).toBe(false);
    expect(hasFilterTable(e, { database: "app", schema: "sales", name: "orders" })).toBe(false);
    expect(filterText({ database: "app", schema: "public", name: "orders" }, "postgres")).toBe("orders");
  });
  it("MongoDB and SQLite keep matching by schema / name only", () => {
    const m = { kind: "mongodb" as const, database: "shop", tables: [t("orders", "crm")] };
    expect(hasFilterTable(m, { schema: "crm", name: "orders" })).toBe(true);
    expect(hasFilterTable(m, { schema: "shop", name: "orders" })).toBe(false);
    const l = { kind: "sqlite" as const, database: null, tables: [t("orders")] };
    expect(hasFilterTable(l, { database: "main", schema: null, name: "orders" })).toBe(true);
  });
});
