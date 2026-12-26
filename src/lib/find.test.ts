import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { conclusion, countText, emptyState, type FindEvent, type FindState, kindBlocked, kindsToSend, nothingToSearch, progressText, reduce, searchControl, shapeOf, whyText } from "@/lib/find";

function run(events: FindEvent[]): FindState {
  return events.reduce(reduce, emptyState("j"));
}

const plan = (total: number): FindEvent => ({ type: "plan", total, withoutColumns: 0, skippedColumns: [], skippedMore: 0 });
type Done = Extract<FindEvent, { type: "done" }>;
const done = (table: string, hits: Done["hits"] = [], unsearched?: Done["unsearched"]): FindEvent => ({
  type: "done",
  table,
  hits,
  unsearched,
});
const hit = (table: string, column: string, count = 1) => ({ kind: "column" as const, table, column, count, filter: "x" });

afterEach(() => setDict("zh", zh));

describe("conclusion", () => {
  it("says 没找到 only when every table was searched", () => {
    const s = run([plan(2), done("a"), done("b"), { type: "end", stopped: false }]);
    expect(conclusion(s, "postgres")).toBe("没找到。");
  });

  it("never says 没找到 when a table couldn't be searched", () => {
    const s = run([plan(3), done("a"), done("b", [], { table: "b", why: "locked", code: "55P03" }), done("c"), { type: "end", stopped: false }]);
    const line = conclusion(s, "mysql")!;
    expect(line).not.toBe("没找到。");
    expect(line).toContain("查过的 2 张表里没找到");
    expect(line).toContain("另有 1 张没查成");
  });

  it("counts what is left when stopped, and says nothing before the end", () => {
    const mid = run([plan(10), { type: "checking", table: "a" }, done("a"), done("b", [hit("b", "x")])]);
    expect(conclusion(mid, "postgres")).toBeNull();
    expect(mid.current).toEqual([]);
    const s = reduce(mid, { type: "end", stopped: true });
    expect(conclusion(s, "postgres")).toBe("已停止：查了 2 张，没查的 8 张。");
    // A failed table is counted by itself (1.18.0): the line and the progress above agree.
    const f = run([plan(13), done("a"), done("b"), done("c", [], { table: "c", why: "noPermission" }), done("d", [], { table: "d", why: "locked" }), { type: "end", stopped: true }]);
    expect(conclusion(f, "postgres")).toBe("已停止：查了 2 张，没查成 2 张（见下面），没查的 9 张。");
    expect(progressText(f, false)).toBe("已查 2 / 13 张表，2 张没查成");
    expect(conclusion(f, "mongodb")).toBe("已停止：查了 2 个集合，没查成 2 个（见下面），没查的 9 个。");
    expect(progressText(mid, false)).toBe("已查 2 / 10 张表");
  });

  // 1.17.0 walk: "the first press of Stop did nothing". One way that happened: Enter in the value
  // box starts the search again while one runs; the panel still shows Stop, with no job to stop.
  it("Stop pressed while the next search is being started stops that one", async () => {
    const calls: string[] = [];
    let started!: (id: string) => void;
    const c = searchControl({
      start: () => new Promise((r) => (started = r)),
      stop: async (id) => void calls.push(id),
    });
    const first = c.start({} as never, false, () => {});
    started("one");
    await first;
    const second = c.start({} as never, true, () => calls.push("shown"));
    await new Promise((r) => setTimeout(r, 0));
    const stop = c.stop();
    started("two");
    await Promise.all([second, stop]);
    expect(calls).toEqual(["one", "shown", "two"]);
    // Closed while starting: stopped too, and never shown.
    const third = c.start({} as never, false, () => calls.push("shown again"));
    c.drop(false);
    started("three");
    await third;
    await new Promise((r) => setTimeout(r, 0));
    expect(calls).toEqual(["one", "shown", "two", "three"]);
    expect(c.job).toBeNull();
  });

  it("says where it was found, and what wasn't searched next to it", () => {
    const s = run([plan(3), done("a", [hit("a", "x"), hit("a", "y")]), done("b", [hit("b", "z", 5000)]), done("c", [], { table: "c", why: "noPermission", code: "42501" }), { type: "end", stopped: false }]);
    expect(conclusion(s, "postgres")).toBe("在 2 张表的 3 列里找到。 另有 1 张表没查成（见下面），那里可能还有。");
    expect(countText(5000, false)).toBe("1000 以上");
    expect(countText(1000, false)).toBe("1000 行");
  });

  it("MongoDB and Redis say what was sampled instead of a bare 没找到", () => {
    const m = run([plan(1), done("c"), { type: "sampled", sampled: { docsPerCollection: 200 } }, { type: "end", stopped: false }]);
    expect(conclusion(m, "mongodb")).toBe("抽样里见过的字段都查过了，没找到。");
    const r = run([plan(2), done("keyNames"), done("keyValues"), { type: "end", stopped: false }]);
    expect(conclusion(r, "redis")).toBe("键名里没有，抽查的值里也没有。");
    const rk = run([
      plan(2),
      done("keyNames", [{ kind: "keyName", table: "k1", column: "", count: 1, filter: "", key: "k1" }]),
      done("keyValues", [{ kind: "keyValue", table: "k1", column: "", count: 1, filter: "", key: "k1" }, { kind: "keyValue", table: "k2", column: "", count: 1, filter: "", key: { hex: "ff" } }]),
      { type: "end", stopped: false },
    ]);
    expect(conclusion(rk, "redis")).toBe("找到 2 个键。");
  });

  it("an error or nothing to search has no conclusion of its own", () => {
    const e = run([{ type: "end", stopped: false, error: { kind: "connection", message: "refused" } }]);
    expect(conclusion(e, "postgres")).toBeNull();
    expect(e.error?.message).toBe("refused");
    const none = run([plan(0), { type: "end", stopped: false }]);
    expect(conclusion(none, "postgres")).toBeNull();
    expect(nothingToSearch(none, false)).toBe("没有要查的表：这个库里没有能放下这个值的列。");
    expect(nothingToSearch(none, true)).toContain("排除");
  });

  it("English counts with plurals", () => {
    setDict("en", en as never);
    const s = run([plan(3), done("a"), done("b", [], { table: "b", why: "locked" }), done("c"), { type: "end", stopped: false }]);
    expect(conclusion(s, "postgres")).toBe("Not found in the 2 tables searched; 1 table couldn’t be searched (see below) and may have it.");
    const f = run([plan(1), done("a", [hit("a", "x")]), { type: "end", stopped: false }]);
    expect(conclusion(f, "postgres")).toBe("Found in 1 column of 1 table.");
    expect(whyText({ table: "t", why: "noPermission", code: "42501" })).toBe("No permission · error code 42501");
  });
});

describe("the value", () => {
  it("reads numbers, dates, UUIDs and ObjectIds; anything else is text", () => {
    expect(shapeOf("42")).toMatchObject({ number: true, date: false });
    expect(shapeOf("-3.14").number).toBe(true);
    expect(shapeOf("2024-02-29").date).toBe(true);
    expect(shapeOf("2023-02-29").date).toBe(false);
    expect(shapeOf("2024-01-02T03:04:05.123").date).toBe(true);
    expect(shapeOf("A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11").uuid).toBe(true);
    expect(shapeOf("507f1f77bcf86cd799439011").objectId).toBe(true);
    // Unfinished input ending in Chinese or emoji is text only.
    for (const v of ["2024-01-0中", "12😀", "客户", "😀", "2024-01-02 03:04:0😀"]) {
      expect(shapeOf(v)).toEqual({ number: false, date: false, uuid: false, objectId: false });
    }
  });

  it("greys out the column types that can't hold it, with the reason", () => {
    expect(kindBlocked("text", "postgres", "abc", "exact")).toBeNull();
    expect(kindBlocked("number", "postgres", "abc", "exact")).toBe("要找的不是数字");
    expect(kindBlocked("number", "postgres", "42", "exact")).toBeNull();
    expect(kindBlocked("number", "postgres", "42", "contains")).toBe("「包含」只查文字");
    expect(kindBlocked("json", "postgres", "42", "exact")).toBe("JSON 列只在「包含」时按文字查");
    expect(kindBlocked("json", "postgres", "x", "contains")).toBeNull();
    expect(kindBlocked("id", "mongodb", "507f1f77bcf86cd799439011", "exact")).toBeNull();
    expect(kindBlocked("id", "postgres", "507f1f77bcf86cd799439011", "exact")).toBe("要找的不是 UUID");
  });

  it("sends the ticked kinds and those not shown for the type", () => {
    expect(kindsToSend("sqlite", new Set(["text"]))).toEqual(["text", "date", "id", "json"]);
    expect(kindsToSend("postgres", new Set(["text", "number"]))).toEqual(["text", "number"]);
    expect(kindsToSend("redis", new Set())).toEqual(["text", "number", "date", "id", "json"]);
  });
});

describe("events", () => {
  it("tracks the tables being searched (two at once) and keeps every hit", () => {
    let s = run([plan(3), { type: "checking", schema: "public", table: "a" }, { type: "checking", schema: "public", table: "b" }]);
    expect(s.current).toEqual(["public.a", "public.b"]);
    s = reduce(s, { type: "done", schema: "public", table: "a", hits: [hit("a", "x")] });
    expect(s.current).toEqual(["public.b"]);
    expect(s.done).toBe(1);
    expect(s.hits).toHaveLength(1);
    s = reduce(s, { type: "end", stopped: false });
    expect(s.current).toEqual([]);
    expect(s.ended).toBe(true);
  });
});
