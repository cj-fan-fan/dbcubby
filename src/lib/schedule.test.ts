import { describe, expect, it } from "vitest";

import { type Action, type RunRecord } from "@/lib/schedule";
import { defaultTemplate, describeSchedule, duplicateTask, expectedExtension, missedText, newTask, runLine, startOfToday, withExtension } from "@/lib/scheduleText";
import { dangerFields, describeScriptDanger, scriptDangers, shownDangers } from "@/lib/scheduleScript";
import { loadLang } from "@/i18n";

const run = (p: Partial<RunRecord>): RunRecord => ({
  id: "r",
  trigger: "schedule",
  status: "ok",
  startedAt: 0,
  finishedAt: 0,
  elapsedMs: 0,
  files: [],
  deleted: [],
  notes: [],
  ...p,
});

describe("describeSchedule", () => {
  it("reads like a sentence", () => {
    expect(describeSchedule({ type: "interval", every: 15, unit: "minutes", anchor: 0 })).toBe("每 15 分钟");
    expect(describeSchedule({ type: "daily", hour: 3, minute: 5 })).toBe("每天 03:05");
    expect(describeSchedule({ type: "weekly", weekdays: [3, 1], hour: 9, minute: 30 })).toBe("每周一、三 09:30");
    expect(describeSchedule({ type: "weekly", weekdays: [5, 4, 3, 2, 1], hour: 9, minute: 0 })).toBe("每工作日 09:00");
    expect(describeSchedule({ type: "weekly", weekdays: [0, 1, 2, 3, 4, 5, 6], hour: 1, minute: 0 })).toBe("每天 01:00");
    expect(describeSchedule({ type: "weekly", weekdays: [0, 6], hour: 1, minute: 0 })).toBe("每周六、日 01:00");
    expect(describeSchedule({ type: "monthly", days: [15, 1], lastDay: true, hour: 0, minute: 0 })).toBe("每月 1、15 号和最后一天 00:00");
    expect(describeSchedule({ type: "monthly", days: [], lastDay: true, hour: 23, minute: 59 })).toBe("每月 最后一天 23:59");
    expect(describeSchedule({ type: "cron", expr: " 0 3 * * * " })).toBe("cron 0 3 * * *");
  });
});

describe("file name templates", () => {
  const backup: Action = { type: "backup", database: "shop", structureOnly: false, gzip: true };
  it("start from the kind and the action", () => {
    expect(defaultTemplate("postgres", backup)).toBe("{conn}_{db}_{yyyyMMdd_HHmm}.sql");
    expect(defaultTemplate("mongodb", backup)).toBe("{conn}_{db}_{coll}_{yyyyMMdd_HHmm}.jsonl");
    expect(defaultTemplate("mongodb", { ...backup, tables: ["orders"] })).toBe("{conn}_{db}_{yyyyMMdd_HHmm}.jsonl");
    expect(defaultTemplate("redis", backup)).toBe("{conn}_{db}_{yyyyMMdd_HHmm}.jsonl");
    expect(defaultTemplate("mysql", { type: "export", sql: "select 1", format: "xlsx", gzip: false })).toBe("{conn}_{task}_{yyyyMMdd_HHmm}.xlsx");
    expect(expectedExtension("mysql", { type: "script", source: { type: "file", path: "/a.sql" }, continueOnError: false, dangers: [] })).toBeNull();
  });
  it("swap only the extension after the last field", () => {
    expect(withExtension("{conn}_{yyyyMMdd}.csv", "json")).toBe("{conn}_{yyyyMMdd}.json");
    expect(withExtension("{conn}_{yyyyMMdd}", "json")).toBe("{conn}_{yyyyMMdd}.json");
    expect(withExtension("a.b_{conn}_{yyyyMMdd}-x.csv.gz", "xlsx")).toBe("a.b_{conn}_{yyyyMMdd}-x.xlsx");
  });
});

describe("tasks", () => {
  it("new ones back up daily at 03:00 and keep 7 files", () => {
    const t = newTask("c1", "redis", "2");
    expect(t.action).toMatchObject({ type: "backup", redisDb: 2, gzip: true });
    expect(t.schedule).toEqual({ type: "daily", hour: 3, minute: 0 });
    expect(t.output?.retention).toEqual({ type: "count", n: 7 });
    expect(newTask("c1", "postgres", "shop").action).toMatchObject({ database: "shop", schema: "public" });
  });
  it("copies are new, off, and a script copy must be confirmed again", () => {
    const t = { ...newTask("c", "mysql", "db"), id: "x", name: "备份", createdAt: 5 };
    const d = duplicateTask(t, ["备份", "备份（副本）"]);
    expect(d).toMatchObject({ id: "", name: "备份（副本 2）", enabled: false, createdAt: 0 });
    const s = duplicateTask(
      { ...t, action: { type: "script", source: { type: "favorite", id: "f" }, continueOnError: false, confirmedHash: "abc", dangers: ["DELETE t"], dangerItems: [{ kind: "delete", why: "noWhere", targets: ["t"] }] } },
      [],
    );
    expect(s.action).toMatchObject({ confirmedHash: null, dangers: [], dangerItems: [] });
  });
  it("count from today at midnight", () => {
    const now = new Date(2026, 11, 11, 15, 30).getTime();
    expect(startOfToday(now)).toBe(new Date(2026, 11, 11).getTime() / 1000);
  });
});

describe("run log lines", () => {
  const bytes = (n: number) => `${n} B`;
  it("say what happened", () => {
    expect(runLine(run({ bytes: 10, files: ["a", "b"], deleted: ["c"] }), bytes)).toBe("成功 · 10 B · 2 个文件 · 删除 1 个旧文件");
    expect(runLine(run({ status: "ok", rows: 1200, affected: 5 }), bytes)).toBe("成功 · 影响 5 行");
    expect(runLine(run({ status: "failed", error: { message: "磁盘空间不足\n详情" } }), bytes)).toBe("失败 · 磁盘空间不足");
    expect(runLine(run({ status: "skipped", notes: ["上一次还在运行"] }), bytes)).toBe("跳过 · 上一次还在运行");
    expect(runLine(run({ status: "missed", missed: { count: 12000, first: 0, last: 0 } }), bytes)).toBe("错过 · 10000+ 次");
    expect(missedText({ count: 3, first: 0, last: 0 })).toBe("3 次");
  });
});

describe("script check", () => {
  it("finds the same dangerous statements as the editor", () => {
    const found = scriptDangers("update t set a = 1;\nselect 1;\ndelete from u where id = 3;\ntruncate table v;", "postgres");
    expect(found).toHaveLength(2);
    expect(describeScriptDanger(found[0])).toMatch(/^UPDATE t：/);
    expect(describeScriptDanger(found[1])).toMatch(/^TRUNCATE v：/);
    expect(scriptDangers("select 1", "mysql")).toEqual([]);
  });

  it("stores what was found and words it in the language of the moment", async () => {
    const found = scriptDangers("update t set a = 1 where 1=1;\ndrop table s.x;", "postgres");
    expect(found).toEqual([
      { kind: "update", why: "alwaysTrue", condition: "1=1", targets: ["t"] },
      { kind: "drop", why: "dropTable", targets: ["s.x"] },
    ]);
    const zh = found.map(describeScriptDanger);
    expect(zh[0]).toMatch(/^UPDATE t：.*1=1/);
    await loadLang("en");
    try {
      const en = found.map(describeScriptDanger);
      expect(en[0]).toMatch(/^UPDATE t: .*1=1/);
      expect(en[1]).toMatch(/^DROP s\.x: /);
      expect(en.join("")).not.toMatch(/[\u4e00-\u9fff]/);
      // Saved: the lines as worded now (what 1.9.0 shows) plus what was found.
      const fields = dangerFields(found);
      expect(fields).toEqual({ dangers: en, dangerItems: found });
      const script = { type: "script" as const, source: { type: "file" as const, path: "/a.sql" }, continueOnError: false };
      // Shown from what was found, in the language of the moment, even if saved in Chinese.
      expect(shownDangers({ ...script, dangers: zh, dangerItems: found })).toEqual(en);
      // A 1.9.0 task holds only the Chinese lines; they are shown as they are.
      expect(shownDangers({ ...script, dangers: ["DELETE t：没有 WHERE 条件"] })).toEqual(["DELETE t：没有 WHERE 条件"]);
      expect(shownDangers({ ...script, dangers: ["DELETE t：没有 WHERE 条件"], dangerItems: [] })).toEqual(["DELETE t：没有 WHERE 条件"]);
    } finally {
      await loadLang("zh");
    }
  });
});
