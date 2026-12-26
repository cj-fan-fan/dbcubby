// @vitest-environment node
// 1.12.0: a MySQL table swapped because of triggers (or its engine) doesn't say
// "different structure or no primary key".
import { beforeAll, describe, expect, it } from "vitest";

import { lang, setDict } from "@/i18n";
import zh from "@/i18n/zh";
import { columnsChanged, type Entry, entryContent, type Preview, rowsLost, type TablePreview, tablesCleared, tablesLinked, tablesLosing } from "@/lib/backup";
import { changeNotes, lossQuestion, methodText, newRowsChoice, rowsText, sqlFileNotes } from "./PreviewPane";

beforeAll(() => setDict("zh", zh));

describe("restore method line", () => {
  it("says why a table is swapped", () => {
    const t = { method: "rebuild", swapReason: "triggers" } as unknown as TablePreview;
    expect(methodText(t, false)).toBe(zh.backup.methodSwap);
    const plain = { method: "rebuild", swapReason: null } as unknown as TablePreview;
    expect(methodText(plain, false)).toBe(zh.backup.methodRebuild);
    expect(lang()).toBe("zh");
  });
});

describe("a SQL file's entry with rows-only tables", () => {
  it("says inserted rows and rows a key change made stay", () => {
    const file = { source: { type: "beforeChange", op: "sqlFile" }, tables: [{ partial: false }, { partial: true }] } as unknown as Entry;
    expect(sqlFileNotes(file)).toEqual([zh.backup.sqlFileFirstChangeNote, zh.backup.sqlFileRowsNote]);
    expect(zh.backup.sqlFileRowsNote).toContain("文件新插入的行、改了主键以后多出来的行不会被删掉");
    const whole = { ...file, tables: [{ partial: false }] } as unknown as Entry;
    expect(sqlFileNotes(whole)).toEqual([zh.backup.sqlFileFirstChangeNote]);
    const other = { source: { type: "beforeChange", op: "query" }, tables: [{ partial: true }] } as unknown as Entry;
    expect(sqlFileNotes(other)).toEqual([]);
  });
});

describe("the restore preview", () => {
  const t = (extra: Partial<TablePreview>) => ({ method: "merge", partial: null, exists: true, structureOnly: false, currentExact: true, countedAll: true, ...extra }) as unknown as TablePreview;
  const say = (x: Partial<TablePreview>) => changeNotes(t(x), false).map((n) => n.text);
  it("a table without a key says how many rows are lost, that none are, or that it isn't known", () => {
    expect(say({ replacesAll: true, newRows: 4 })).toEqual(["这张表没有主键，会整表放回，备份之后新加的 4 行会丢"]);
    expect(say({ replacesAll: true, newRows: 0 })).toEqual(["这张表没有主键，会整表放回；备份之后没有新加的行，不会丢"]);
    expect(say({ replacesAll: true, newRows: null, countedAll: false })).toEqual(["这张表没有主键，会整表放回，备份之后新加的行会丢；没数出有几行"]);
  });
  it("keys put back, and rows that stay because they don't match", () => {
    expect(say({ keysBack: 3, keysKept: 1 })).toEqual(["3 行的主键被改过，会把主键改回去；如果新键那一行是后来新加的、内容又一样，也会被改回去", "1 行用着改过以后的主键，认不准还是不是原来那行，会留着，不需要的话自己删"]);
  });
  it("a backup of some rows never deletes one, so there is nothing to choose", () => {
    const p = t({ id: "orders", selected: true, partial: "id = 1", keysKept: 2, newRows: null });
    for (const del of [false, true]) {
      expect(changeNotes(p, false, del).map((n) => n.text)).toEqual([zh.backup.partialNote, "2 行用着改过以后的主键，认不准还是不是原来那行，会留着，不需要的话自己删"]);
    }
    expect(newRowsChoice([p])).toEqual({ any: false, all: 0, kept: 0, withoutKey: [] });
    const pv = { tables: [p] } as unknown as Preview;
    expect([rowsLost(pv, true), rowsLost(pv, false)]).toEqual([{ rows: 0, uncounted: [] }, { rows: 0, uncounted: [] }]);
    expect(tablesLosing(pv, true)).toEqual([]);
    // A whole table counts them among its new rows, said on their own line.
    expect(changeNotes(t({ keysKept: 2, newRows: 3 }), false, true)).toEqual([]);
  });
  it("rows of other tables that go along are said in the card, the question and nowhere denied", () => {
    const p = t({ id: "orders", selected: true, newRows: 1, cascade: [{ table: "visits", rows: 3, action: "cascade" }, { table: "holds", rows: 1, action: "restrict" }], cascadeFurther: ["notes"] });
    const c = t({ id: "visits", selected: true, partial: "id = 1", linkedFrom: ["orders"] });
    expect(changeNotes(c, false, true).map((n) => n.text)).toEqual([zh.backup.partialNoteLinked, "这张表用外键连着 orders：那边删掉行时，这里指着它们的行也可能一起删掉或改掉"]);
    const pv = { tables: [p, c] } as unknown as Preview;
    expect([tablesLinked(pv, true), tablesLinked(pv, false)]).toEqual([["visits", "notes"], []]);
    expect(lossQuestion(rowsLost(pv, true), false, false, tablesLosing(pv, true), tablesLinked(pv, true))).toMatch(/orders 里备份之后新加的 1 行[\s\S]*\n外键连着的 visits、notes 里.*恢复前会先备份这些表/);
    expect(lossQuestion({ rows: 1, uncounted: [] }, true, false, ["orders"], ["visits"])).toContain("撤销前会先备份这些表");
    // No new row, but the whole table is put back: its children still go.
    const whole = { tables: [t({ ...p, replacesAll: true, newRows: 0 })] } as unknown as Preview;
    expect(lossQuestion(rowsLost(whole, false), false, false, [], tablesLinked(whole, false))).toContain("visits、notes");
  });
  it("foreign keys that old values clear are asked about, also when no row goes", () => {
    const pv = { tables: [t({ id: "orders", selected: true, newRows: 0, cascadeCleared: ["visits", "notes"] }), t({ id: "off", selected: false, cascadeCleared: ["x"] })] } as unknown as Preview;
    expect(tablesCleared(pv)).toEqual(["visits", "notes"]);
    const ask = (p: Preview) => lossQuestion(rowsLost(p, false), false, false, tablesLosing(p, false), tablesLinked(p, false), tablesCleared(p));
    expect(ask(pv)).toBe("把旧值放回去时，visits、notes 里用外键连着的值可能跟着改、被清空或改成默认值。动手之前会先备份这些表。");
    expect(ask({ tables: [t({ id: "orders", selected: true, newRows: 0 })] } as unknown as Preview)).toBeNull();
  });
  it("columns that go or change type with the structure are asked about once, with everything else", () => {
    const pv = { tables: [t({ id: "public.a", name: "a", selected: true, newRows: 0, droppedColumns: ["n", "m"], retypedColumns: ["v"] }), t({ id: "off", selected: false, droppedColumns: ["x"] })] } as unknown as Preview;
    const ask = (p: Preview, undo = false, rows = 0) => lossQuestion({ rows, uncounted: [] }, undo, false, ["a"], [], [], columnsChanged(p));
    const dropped = "后来加的列 a.n、a.m 会连同里面的值一起删掉。";
    const retyped = "列 a.v 会改回原来的类型，里面的值可能会变（比如小数变成整数，放不下的会被截短或改成别的值）。";
    expect(ask(pv)).toBe([dropped, retyped, "恢复前会先备份现在的样子，之后可以撤销。"].join("\n"));
    expect(ask(pv, true)).toBe([dropped, retyped, "撤销前会先备份现在的样子。"].join("\n"));
    // With rows that go: the same question, more lines.
    expect(ask(pv, false, 2)).toMatch(/^恢复时会删掉 a 里备份之后新加的 2 行[\s\S]*\n后来加的列 a\.n、a\.m /);
    expect(ask({ tables: [t({ id: "a", selected: true })] } as unknown as Preview)).toBeNull();
  });
  it("which number is which", () => {
    expect(rowsText(t({ backupRows: 2, currentRows: 1 }))).toBe("备份里 2 → 现在 1");
    expect(rowsText(t({ backupRows: 2, exists: false }))).toBe("备份里 2 → 现在 —");
  });
  it("asks only when rows go; what couldn't be counted is said", () => {
    expect(lossQuestion({ rows: 0, uncounted: [] }, true, false, [])).toBeNull();
    expect(lossQuestion({ rows: 3, uncounted: [] }, false, false, ["lines"])).toContain("lines 里备份之后新加的 3 行");
    expect(lossQuestion({ rows: 3, uncounted: [] }, true, true, ["orders"])).toContain("orders 里恢复之前没有的 3 份文档");
    expect(lossQuestion({ rows: 1, uncounted: ["lines"] }, false, false, ["a", "b", "c", "d"])).toMatch(/a、b、c 等 4 张表 里.*1 行[\s\S]*\nlines .*没数出有几行/);
  });
  it("a row added later under the same key is said to be overwritten", () => {
    expect(say({ changedRows: 1 })[0]).toContain("如果是后来新加的行，会被盖掉");
  });
  it("the choice and the confirmation say the same number", () => {
    const tables = [t({ id: "orders", selected: true, newRows: 46 }), t({ id: "lines", selected: true, replacesAll: true, newRows: 2 }), t({ id: "logs", selected: true, partial: "x", newRows: 9 })];
    const choice = newRowsChoice(tables);
    expect(choice).toEqual({ any: true, all: 48, kept: 46, withoutKey: ["lines"] });
    const p = { tables } as unknown as Preview;
    expect(rowsLost(p, true).rows).toBe(choice.all);
    expect(tablesLosing(p, true)).toEqual(["orders", "lines"]);
    // Kept: only the table without a key loses rows.
    expect(rowsLost(p, false).rows).toBe(choice.all - choice.kept);
    expect(tablesLosing(p, false)).toEqual(["lines"]);
  });
  it("structure only is said only where a table has no data", () => {
    const part = { partial: true, structureOnly: false, name: "a", schema: null, rows: 1 };
    const whole = { ...part, partial: false };
    const e = (content: Entry["content"], tables: Entry["tables"], kind: Entry["kind"] = "postgres") => entryContent({ content, tables, kind });
    expect(e("rows", [part, part, whole])).toBe("部分行，其中 1 张表是整表");
    expect(e("mixed", [part, whole, whole])).toBe("部分行，其中 2 张表是整表");
    expect(e("rows", [part])).toBe("部分行");
    expect(e("rows", [whole])).toBe("结构和数据");
    expect(e("mixed", [whole, { ...whole, structureOnly: true }])).toBe("部分表只有结构");
    expect(e("rows", [part], "mongodb")).toBe("部分文档");
    expect(e("structure", [{ ...whole, structureOnly: true }])).toBe("只有结构");
  });
});
