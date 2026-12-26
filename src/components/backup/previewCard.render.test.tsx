// 1.15.1: what a table's card says before a restore.
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";

import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { leftOutNotes, type TablePreview } from "@/lib/backup";

import { RestoreDone } from "./BackupTabView";
import { StopButton, TableCard } from "./PreviewPane";

const markup = (extra: Partial<TablePreview>) => {
  const t = {
    id: "p", schema: null, name: "p", selected: true, managed: false, backupRows: 2, currentRows: 3, currentExact: true, exists: true, structureOnly: false, partial: null, key: ["id"],
    method: "merge", blocked: null, changes: [], newRows: 1, changedRows: 0, missingRows: 0, countedAll: true, cascade: [], triggersFire: [], keep: [], rebuild: [], lost: [], newName: null, expired: null,
    ...extra,
  } as unknown as TablePreview;
  return renderToStaticMarkup(<TableCard t={t} checked onToggle={() => {}} deleteNew />);
};
const card = (extra: Partial<TablePreview>) => markup(extra).replace(/<[^>]+>/g, "").replace(/&#x27;/g, "'");
afterAll(() => setDict("zh", zh));
afterEach(() => vi.useRealTimers());
// "Now" for the tests that name a backup by its time: times taken from the clock could fall at the
// end of a minute.
const NOW = new Date(2026, 5, 1, 12, 30).getTime();
const today = () => vi.useFakeTimers({ now: NOW, toFake: ["Date"] });

it("full-text indexes: rebuilt ones, and ones a restore doesn't update", () => {
  const both = { rebuild: [{ kind: "searchIndex", name: "ext" }], lost: [{ kind: "searchIndex", name: "own" }] } as Partial<TablePreview>;
  setDict("zh", zh);
  expect(card(both)).toContain("全文搜索索引 ext（按恢复后的内容）");
  expect(card(both)).toContain("全文搜索索引 own（恢复时不会更新它，放回来的行可能搜不到）");
  setDict("en", en as never);
  expect(card(both)).toContain("Full-text index own (a restore doesn’t update it");
});

it("triggers of linked tables", () => {
  setDict("zh", zh);
  expect(card({ linkedTriggers: ["c", "g"] })).toContain("c、g 上有触发器，那里的行被删或被改时会运行；触发器再改到的别的表没有备份，撤销也回不来");
  expect(card({ linkedTriggers: [] })).not.toContain("触发器");
  setDict("en", en as never);
  expect(card({ linkedTriggers: ["c"] })).toContain("c: triggers there run when rows are deleted or changed.");
});

it("a swapped table without a key: rows pointing at it stay", async () => {
  const { tablesLinked } = await import("@/lib/backup");
  const cascade = [{ table: "c", rows: 2, action: "dangling" }, { table: "d", rows: 1, action: "cascade" }];
  setDict("zh", zh);
  expect(card({ replacesAll: true, cascade })).toContain("c 里指着这张表的行不会跟着删，可能会指向不存在的行");
  setDict("en", en as never);
  expect(card({ replacesAll: true, cascade })).toContain("Rows of c that point at this table stay and may point at nothing");
  // With a key: the restore looks for them itself, at the last moment.
  const stops = [{ table: "c", rows: null, action: "stops" }];
  expect(card({ cascade: stops })).toContain("if rows of c point at the new rows to delete, the restore stops and nothing changes");
  setDict("zh", zh);
  expect(card({ cascade: stops })).toContain("c 里要是有行指着要删的新行，恢复会停下来，什么都不改");
  expect(tablesLinked({ tables: [{ selected: true, partial: null, cascade: stops }] } as never, true)).toEqual([]);
  // Not among the tables whose rows are said to go.
  expect(tablesLinked({ tables: [{ selected: true, partial: null, cascade }] } as never, true)).toEqual(["d"]);
});

it.each(["zh", "en"] as const)("what the swap leaves or stops for is said on its own, not as deleted along (%s)", (l) => {
  setDict(l, l === "zh" ? zh : (en as never));
  const lines = (over: Parameters<typeof card>[0]) => [...markup(over).matchAll(/<div class="text-\[11\.5px\] text-warning">([^<]*)<\/div>/g)].map((m) => m[1]);
  const c = (table: string, action: string, rows: number | null = null) => ({ table, rows, action });
  const along = l === "zh" ? "删掉新增的行会连带：d 的 1 行一起删掉" : "Deleting the added rows also affects: 1 row of d deleted too";
  const whole = l === "zh" ? "整表放回会先删掉现在的行，会连带：d 的 1 行一起删掉" : "Putting the whole table back deletes its rows first, which also affects: 1 row of d deleted too";
  const stops = (t: string) => (l === "zh" ? `这张表要整张换掉，外键不起作用；${t} 里要是有行指着要删的新行，恢复会停下来，什么都不改` : `This table is swapped for a new one, where foreign keys do nothing; if rows of ${t} point at the new rows to delete, the restore stops and nothing changes`);
  const dangling = l === "zh" ? "c 里指着这张表的行不会跟着删，可能会指向不存在的行（这张表要整张换掉，外键不起作用）" : "Rows of c that point at this table stay and may point at nothing (it is swapped for a new one, where foreign keys do nothing)";
  // Nothing else: no 「会连带」 in front.
  expect(lines({ newRows: 0, cascade: [c("a", "stops"), c("b", "stops")] })).toEqual([stops("a"), stops("b")]);
  expect(lines({ newRows: 0, replacesAll: true, cascade: [c("c", "dangling", 2)] })).toEqual([dangling]);
  // With rows that do go along: a line each.
  expect(lines({ newRows: 0, cascade: [c("a", "stops"), c("d", "cascade", 1)] })).toEqual([along, stops("a")]);
  expect(lines({ newRows: 0, replacesAll: true, cascade: [c("c", "dangling", 2), c("d", "cascade", 1)] })).toEqual([whole, dangling]);
});

it("columns that go, or change their type, with what is in them", () => {
  const warn = (over: Partial<TablePreview>) => [...markup(over).matchAll(/<div class="text-\[11\.5px\] text-warning">([^<]*)<\/div>/g)].map((m) => m[1]);
  const t = { method: "structure", structureOnly: true, newRows: null, changes: ["删除列 n"], droppedColumns: ["n", "m"], retypedColumns: ["v"] } as Partial<TablePreview>;
  setDict("zh", zh);
  expect(warn(t)).toEqual(["后来加的列 n、m 会连同里面的值一起删掉。", "列 v 会改回原来的类型，里面的值可能会变（比如小数变成整数，放不下的会被截短或改成别的值）。"]);
  expect(warn({ ...t, droppedColumns: [], retypedColumns: [] })).toEqual([]);
  setDict("en", en as never);
  expect(warn(t)).toEqual(["Columns added since are deleted with the values in them: n, m.", "Columns going back to their old type, where values may change (a decimal may become a whole number, and values that don’t fit are cut short or replaced): v."]);
});

it("the result of a table restored from a backup without data claims no rows", () => {
  const done = (method: string) => renderToStaticMarkup(<RestoreDone outcome={{ beforeId: null, tables: [{ id: "a", method, updated: 0, inserted: 0, deleted: 0, rebuilt: [], lost: [], newName: null }], linked: [], elapsedMs: 1 } as never} onUndo={null} undoing={false} />);
  setDict("zh", zh);
  expect(done("structure")).toContain("a：只有结构，行没有动");
  expect(done("merge")).toContain("a：改回 0 行");
  setDict("en", en as never);
  expect(done("structure")).toContain("a: structure only, no rows touched");
});

it("a Redis restore counts keys", () => {
  setDict("en", en as never);
  const one = renderToStaticMarkup(<RestoreDone keys outcome={{ beforeId: null, tables: [{ id: "db0", method: "merge", updated: "1", inserted: 0, deleted: 0, rebuilt: [], lost: [], newName: null }], linked: [], elapsedMs: 1 } as never} onUndo={null} undoing={false} />);
  expect(one).toContain("db0: 1 key put back");
  const done = renderToStaticMarkup(<RestoreDone keys outcome={{ beforeId: null, tables: [{ id: "db0", method: "merge", updated: 2, inserted: 1, deleted: 0, rebuilt: [], lost: [], newName: null }], linked: [], elapsedMs: 1 } as never} onUndo={null} undoing={false} />);
  expect(done).toContain("db0: 2 keys put back, 1 added, 0 deleted");
  setDict("zh", zh);
  expect(renderToStaticMarkup(<RestoreDone keys outcome={{ beforeId: null, tables: [{ id: "db0", method: "merge", updated: 2, inserted: 1, deleted: 0, rebuilt: [], lost: [], newName: null }], linked: [], elapsedMs: 1 } as never} onUndo={null} undoing={false} />)).toContain("db0：改回 2 个 key，补上 1 个，删掉 0 个");
  setDict("en", en as never);
});

it("keys a Redis restore couldn't put back, and what hangs on a table, are named on a card that isn't green", () => {
  const keys = [
    { name: "user:7", partly: false, reason: "NOPERM No permissions to access a key" },
    { name: "0x6b00ff", partly: true, reason: "OOM command not allowed when used memory > 'maxmemory'." },
  ];
  const out = (t: object) => ({ beforeId: "b1", tables: [{ id: "db0", method: "merge", updated: 2, inserted: 0, deleted: 0, rebuilt: [], lost: [], newName: null, ...t }], linked: [], elapsedMs: 1 }) as never;
  const html = (t: object) => renderToStaticMarkup(<RestoreDone keys outcome={out(t)} onUndo={() => {}} undoing={false} />);
  const text = (t: object) => html(t).replace(/<[^>]+>/g, "|");
  setDict("zh", zh);
  const two = { lostKeys: keys, lostKeyCount: 3 };
  expect(html(two)).not.toContain("bg-success");
  expect(html({})).toContain("bg-success");
  expect(text(two)).toContain("恢复做完了（用了 1 ms），但有些没能照备份放回去，见下面。");
  expect(text(two)).toContain("3 个 key 没能照备份放回去：");
  // The name and the server's answer stay apart.
  expect(text(two)).toContain("|user:7|| · 没有恢复||NOPERM No permissions to access a key|");
  expect(text(two)).toContain("|0x6b00ff|| · 可能只写了一部分||OOM command not allowed");
  expect(text(two)).toContain("还有 1 个没有列出来");
  expect(text(two)).toContain("接下来可以撤销这次恢复");
  expect(text(two)).toContain("撤销这次恢复");
  // Other databases: a trigger or foreign key that couldn't be created again.
  const sql = renderToStaticMarkup(<RestoreDone outcome={out({ id: "public.t", lost: [{ kind: "trigger", name: "t_audit" }, { kind: "foreignKey", name: "fk_owner" }] })} onUndo={null} undoing={false} />);
  expect(sql).not.toContain("bg-success");
  expect(sql.replace(/<[^>]+>/g, "")).toContain("没能放回去（要自己补）：触发器 t_audit");
  setDict("en", en as never);
  expect(text(two)).toContain("Restore finished in 1 ms, but some things couldn’t be put back as in the backup (see below).");
  expect(text(two)).toContain("3 keys couldn’t be put back as in the backup:");
  expect(text(two)).toContain("|user:7|| · not restored||NOPERM");
  expect(text(two)).toContain("|0x6b00ff|| · may be only partly written||OOM");
  expect(text(two)).toContain("1 more not listed");
  expect(text(two)).toContain("Next, you can undo this restore");
  expect(renderToStaticMarkup(<RestoreDone outcome={out({ lost: [{ kind: "trigger", name: "t_audit" }] })} onUndo={null} undoing={false} />).replace(/<[^>]+>/g, "")).toContain("Couldn’t be put back (add them yourself): ");
});

it("a key a restore deleted and couldn't write again is said to be gone, and where its old value is, named to the second", () => {
  today();
  const made = new Date(2026, 5, 1, 12, 29, 7).getTime();
  const time = "12:29:07";
  const keys = [
    { name: "user:7", partly: false, gone: true, reason: "OOM command not allowed when used memory > 'maxmemory'." },
    { name: "user:8", partly: false, reason: "OOM command not allowed when used memory > 'maxmemory'." },
  ];
  const out = (t: object, o: object = {}) => ({ beforeId: "b1", beforeCreatedMs: made, tables: [{ id: "db0", method: "merge", updated: 0, inserted: 0, deleted: 0, rebuilt: [], lost: [], newName: null, ...t }], linked: [], elapsedMs: 1, ...o }) as never;
  const text = (t: object, o?: object) => renderToStaticMarkup(<RestoreDone keys outcome={out(t, o)} onUndo={() => {}} undoing={false} />).replace(/<[^>]+>/g, "|");
  setDict("zh", zh);
  const gone = { lostKeys: keys, lostKeyCount: 2, goneKeyCount: 1 };
  expect(text(gone)).toContain("|user:7|| · 原来的值已经删掉，备份里的值没写进去，现在库里没有这个 key||OOM command not allowed");
  expect(text(gone)).toContain("|user:8|| · 没有恢复||OOM");
  // Undoing writes the old values back, so it needs the cause fixed first too.
  expect(text(gone)).toContain(`没有了的 key，原来的值在这次恢复之前自动做的那份备份里（备份列表里 ${time} 的“恢复之前”）。先解决上面说的原因（比如账号的权限、内存上限），再撤销这次恢复，或者在备份列表里把那份恢复一次，就能放回去；`);
  expect(text(gone)).not.toContain("接下来可以撤销这次恢复");
  // None gone: as before.
  const notGone = { lostKeys: [keys[1]], lostKeyCount: 1 };
  expect(text(notGone)).toContain("接下来可以撤销这次恢复");
  expect(text(notGone)).not.toContain("没有了的 key");
  setDict("en", en as never);
  expect(text(gone)).toContain("|user:7|| · the old value was deleted and the backup’s wasn’t written: the key isn’t in the database now||OOM");
  expect(text(gone)).toContain(`For the keys that are gone, the old values are in the backup made automatically before this restore (“Before restore”, ${time}, in the backup list). First fix the cause above (such as the account’s permissions or the memory limit), then undo this restore or restore that backup from the list to put them back,`);
});

it("after an undo, the keys not put back point to the backup it was undoing, by its time to the second", async () => {
  today();
  const { UndoLost } = await import("./PreviewPane");
  const b1 = new Date(2026, 5, 1, 12, 27, 10).getTime();
  const keys = [{ name: "user:7", partly: false, gone: true, reason: "OOM command not allowed when used memory > 'maxmemory'." }];
  // The undo makes a "before restore" backup of its own (`beforeCreatedMs`).
  const out = (b2: number) => ({ beforeId: "b2", beforeCreatedMs: b2, tables: [{ id: "db0", method: "merge", updated: 0, inserted: 0, deleted: 0, rebuilt: [], lost: [], newName: null, lostKeys: keys, lostKeyCount: 1, goneKeyCount: 1 }], linked: [], elapsedMs: 1 }) as never;
  const text = (b2: number) => renderToStaticMarkup(<UndoLost outcome={out(b2)} from={b1} />).replace(/<[^>]+>/g, "|");
  setDict("zh", zh);
  expect(text(NOW)).toContain("|user:7|| · 原来的值已经删掉，备份里的值没写进去，现在库里没有这个 key||");
  expect(text(NOW)).toContain("要放回去的值都还在备份列表里 12:27:10 的那份“恢复之前”里：先解决上面说的原因（比如账号的权限、内存上限），再把那份恢复一次。");
  // The undo's own made the same minute: the seconds tell them apart.
  expect(text(b1 + 20_000)).toContain("要放回去的值都还在备份列表里 12:27:10 的那份“恢复之前”里：");
  // Both made the same second: the earlier one.
  expect(text(b1 + 300)).toContain("要放回去的值都还在备份列表里 12:27:10 的“恢复之前”里（这个时间有两份，是较早的那份）");
  setDict("en", en as never);
  expect(text(NOW)).toContain("The values to put back are still in the “Before restore” backup of 12:27:10 in the backup list: fix the cause above (such as the account’s permissions or the memory limit), then restore that backup again.");
  expect(text(b1 + 20_000)).toContain("The values to put back are still in the “Before restore” backup of 12:27:10 in the backup list:");
  expect(text(b1 + 300)).toContain("still in the earlier of the two “Before restore” backups of 12:27:10 in the backup list");
});

describe("keys that are gone are counted on the headline, and the next steps go by that count, not by the 100 listed", () => {
  const oom = "OOM command not allowed when used memory > 'maxmemory'.";
  const str = (i: number) => ({ name: `s${i}`, partly: false, reason: oom });
  const hash = (i: number) => ({ name: `h${i}`, partly: false, gone: true, reason: oom });
  // As a restore lists them: strings that weren't written came first (their old values stay),
  // the hashes that are gone came after the list was full and took the place of the last ones.
  const listed = { lostKeys: [...Array.from({ length: 88 }, (_, i) => str(i)), ...Array.from({ length: 12 }, (_, i) => hash(i))], lostKeyCount: 134, goneKeyCount: 12 };
  // Only the count says so.
  const counted = { lostKeys: Array.from({ length: 100 }, (_, i) => str(i)), lostKeyCount: 134, goneKeyCount: 12 };
  const made = new Date(2026, 5, 1, 12, 29).getTime();
  const b1 = new Date(2026, 5, 1, 12, 27).getTime();
  const out = (t: object) => ({ beforeId: "b1", beforeCreatedMs: made, tables: [{ id: "db0", method: "merge", updated: 0, inserted: 0, deleted: 0, rebuilt: [], lost: [], newName: null, ...t }], linked: [], elapsedMs: 1 }) as never;
  const restored = (t: object) => renderToStaticMarkup(<RestoreDone keys outcome={out(t)} onUndo={() => {}} undoing={false} />).replace(/<[^>]+>/g, "|");
  const undone = async (t: object) => {
    const { UndoLost } = await import("./PreviewPane");
    return renderToStaticMarkup(<UndoLost outcome={out(t)} from={b1} />).replace(/<[^>]+>/g, "|");
  };

  it("zh", async () => {
    today();
    setDict("zh", zh);
    for (const t of [listed, counted]) {
      expect(restored(t)).toContain("|134 个 key 没能照备份放回去，其中 12 个现在库里没有了：|");
      expect(restored(t)).toContain("还有 34 个没有列出来");
      expect(restored(t)).toContain("没有了的 key，原来的值在这次恢复之前自动做的那份备份里（备份列表里 12:29:00 的“恢复之前”）。");
      expect(restored(t)).not.toContain("接下来可以撤销这次恢复");
      expect(await undone(t)).toContain("|134 个 key 没能照备份放回去，其中 12 个现在库里没有了：|");
      expect(await undone(t)).toContain("要放回去的值都还在备份列表里 12:27:00 的那份“恢复之前”里");
    }
    // None gone: the headline as before.
    expect(restored({ lostKeys: [str(0)], lostKeyCount: 1 })).toContain("|1 个 key 没能照备份放回去：|");
  });

  it("en", async () => {
    today();
    setDict("en", en as never);
    for (const t of [listed, counted]) {
      expect(restored(t)).toContain("|134 keys couldn’t be put back as in the backup; 12 are no longer in the database:|");
      expect(restored(t)).toContain("34 more not listed");
      expect(restored(t)).toContain("For the keys that are gone, the old values are in the backup made automatically before this restore");
      expect(restored(t)).not.toContain("Next, you can undo this restore");
      expect(await undone(t)).toContain("|134 keys couldn’t be put back as in the backup; 12 are no longer in the database:|");
    }
    expect(restored({ lostKeys: [hash(0)], lostKeyCount: 1, goneKeyCount: 1 })).toContain("|1 key couldn’t be put back as in the backup; 1 is no longer in the database:|");
    expect(restored({ lostKeys: [str(0)], lostKeyCount: 1 })).toContain("|1 key couldn’t be put back as in the backup:|");
  });
});

it("what a backup doesn't have, and what a restored table isn't any more", () => {
  const warn = (html: string) => [...html.matchAll(/<div class="text-\[11\.5px\] text-warning">([^<]*)<\/div>/g)].map((m) => m[1]);
  const notices = [{ code: "partitionsApart", tables: ["public.p1", "public.p2"] }, { code: "notAttached", tables: ["public.top"] }] as const;
  const done = (over: object) => renderToStaticMarkup(<RestoreDone outcome={{ beforeId: null, tables: [{ id: "a", method: "structure", updated: 0, inserted: 0, deleted: 0, rebuilt: [], lost: [], newName: null, ...over }], linked: [], elapsedMs: 1 } as never} onUndo={null} undoing={false} />);
  setDict("zh", zh);
  const zhTexts = ["原来是分区表，恢复出来是普通表：它自己是空的，行在 public.p1、public.p2 里", "原来是 public.top 的分区或子表，恢复出来的表没有挂回去，从 public.top 查不到这里的行"];
  expect(warn(markup({ exists: false, newRows: null, notices: notices as never }))).toEqual(zhTexts);
  expect(warn(done({ notices }))).toEqual(zhTexts);
  expect(done({ notices })).toContain("a：只建了结构，里面没有行");
  // Said once when that is all there is to say.
  expect(warn(done({ notices: [{ code: "structureMade", tables: [] }] }))).toEqual([]);
  expect(warn(done({ method: "newTable", newName: "a_restored", notices: [{ code: "structureMade", tables: [] }] }))).toEqual(["只建结构，里面没有行"]);
  expect(done({})).toContain("a：只有结构，行没有动");
  const left = { tables: [{ schema: "public", name: "q", rows: 0, structureOnly: true, partial: false, relation: { partitioned: true, leftOut: [{ why: "foreignTable", tables: ["public.q2"] }] } }, { schema: "public", name: "r", rows: 0, structureOnly: true, partial: false, relation: { leftOut: [{ why: "rowSecurity", tables: ["public.r"] }, { why: "something new", tables: ["x"] }] } }] };
  expect(leftOutNotes(left)).toEqual(["外部表 public.q2 里的行没有存进备份", "public.r 的行这个账号看不全（行级权限），只存了结构"]);
  expect(leftOutNotes({ tables: [{ schema: null, name: "a", rows: 1, structureOnly: false, partial: false }] })).toEqual([]);
  setDict("en", en as never);
  expect(warn(done({ notices }))[0]).toBe("It was a partitioned table and comes back as a plain one: it’s empty itself, and the rows are in public.p1, public.p2");
  expect(done({ notices: [{ code: "structureMade", tables: [] }] })).toContain("a: only the structure was created, with no rows");
});

it("an undo: what the restore made goes whole, with its rows, or stays; each is said", async () => {
  const { lossQuestion, madeNotes, newRowsChoice, undoneText } = await import("./PreviewPane");
  const { rowsLost, tablesDropped, tablesLosing } = await import("@/lib/backup");
  const drop = { method: "drop", replacesAll: true, newRows: 5, currentRows: 5 } as Partial<TablePreview>;
  const pv = (over: object) => ({ tables: [{ id: "kept", selected: true, partial: null, method: "merge", exists: true, countedAll: true, newRows: 2 }, { id: "p", selected: true, partial: null, exists: true, countedAll: true, ...drop, ...over }] }) as never;
  const ask = (p: never) => lossQuestion(rowsLost(p, true), true, false, tablesLosing(p, true), [], [], undefined, tablesDropped(p));
  setDict("zh", zh);
  expect(card(drop)).toContain("整张会删掉");
  expect(card(drop)).toContain("现在里面的 5 条数据一起删掉，删之前先整份备份");
  expect(card(drop)).not.toContain("主键");
  expect(card({ ...drop, countedAll: false, newRows: null })).toContain("没数出有几条");
  expect(card({ method: "leave", newRows: null })).toContain("留着，不删");
  // All the rows are in the number sent; the question says the two kinds apart.
  expect(rowsLost(pv({}), true).rows).toBe(7);
  expect(ask(pv({}))).toContain("p 是恢复时建出来的，整张会删掉，现在里面有 5 条数据");
  expect(ask(pv({}))).toContain("撤销时删掉 kept 里恢复之前没有的 2 行");
  // The lock is said where there is one: not for collections, nor when nothing made goes.
  expect(ask(pv({}))).toContain("删之前会先锁住这些表比对一遍");
  expect(ask(pv({ method: "leave" })) ?? "").not.toContain("锁住");
  expect(lossQuestion(rowsLost(pv({}), true), true, true, ["kept"], [], [], undefined, tablesDropped(pv({})))).not.toContain("锁住");
  expect(ask(pv({ newRows: 0 }))).toContain("整张会删掉，现在里面有 0 条数据");
  expect(ask(pv({ countedAll: false, newRows: null }))).not.toContain("没数出有几行。");
  expect(newRowsChoice((pv({}) as { tables: TablePreview[] }).tables)).toMatchObject({ all: 2, kept: 2, withoutKey: [] });
  const out = (method: string) => ({ beforeId: null, elapsedMs: 1, tables: [{ id: "p", method, deleted: 5 }] }) as never;
  expect(madeNotes(out("drop"))).toEqual(["p：整张删掉了，里面有 5 条数据", "删掉的先备份过，在备份列表里，可以用来恢复。"]);
  expect(madeNotes(out("leave"))).toEqual(["p 留着，没有删"]);
  // "As before the restore" isn't said when what it made is still there (1.15.2).
  expect(undoneText(out("leave"), 0, false)).toBe("已撤销。恢复时建出来的留着，别的回到恢复之前的样子。");
  expect(undoneText(out("drop"), 0, false)).toBe("已撤销，表回到恢复之前的样子。");
  expect(undoneText(out("leave"), 3, false)).toBe("已撤销。恢复之前没有的 3 行按你选的留着。");
  expect(madeNotes({ beforeId: null, elapsedMs: 1, tables: [{ id: "p", method: "leave", why: "p 在备份之后又变了，留着没有删" }] } as never)).toEqual(["p 在备份之后又变了，留着没有删"]);
  // All or none: one sentence for all of them, not a line each (PreviewPane shows it on its own).
  expect(madeNotes({ beforeId: null, elapsedMs: 1, madeKept: "x 在备份之后又变了。所以恢复时建的表都留着，没有删（p、x）。", tables: [{ id: "p", method: "leave" }, { id: "x", method: "leave" }] } as never)).toEqual([]);
  setDict("en", en as never);
  expect(card(drop)).toContain("All 5 records there now go too");
  expect(ask(pv({}))).toContain("Undoing deletes it whole, with the 5 records there now.");
});

it("a restore or an undo that runs can be stopped", () => {
  setDict("zh", zh);
  expect(renderToStaticMarkup(<StopButton connId="c" />)).toContain("停止</button>");
  setDict("en", en as never);
  expect(renderToStaticMarkup(<StopButton connId="c" />)).toContain("Stop</button>");
});
