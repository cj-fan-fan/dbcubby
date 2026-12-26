import { describe, expect, it } from "vitest";

import type { Activity } from "@/lib/agent";
import { ago, countdown, decisionLabel, dismissKey, editorTarget, levelChoices, parseSensitive, sameSensitive, sensitiveText, shownStatement, syncReason, toolLabel } from "@/lib/agentText";
import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";

describe("levelChoices", () => {
  it("disables write on production, with the reason", () => {
    const prod = levelChoices("postgres", "prod");
    expect(prod.map((c) => c.value)).toEqual(["none", "schema", "read", "write"]);
    expect(prod.find((c) => c.value === "write")?.disabled).toContain("生产连接最多只读");
    expect(prod.filter((c) => c.disabled).length).toBe(1);
  });
  it("allows every level elsewhere", () => {
    for (const env of ["dev", "test"] as const) {
      expect(levelChoices("mysql", env).every((c) => c.disabled === null)).toBe(true);
    }
  });
  it("words the levels per kind", () => {
    expect(levelChoices("redis", "dev")[1].hint).toContain("不读值");
    expect(levelChoices("mongodb", "dev")[1].hint).toContain("集合");
    expect(levelChoices("sqlite", "dev")[1].hint).toContain("外键");
  });
});

describe("parseSensitive", () => {
  it("reads SQL columns", () => {
    expect(parseSensitive("users.email", "mysql")).toEqual({ table: "users", name: "email" });
    expect(parseSensitive(" app.users.phone ", "postgres")).toEqual({ schema: "app", table: "users", name: "phone" });
    expect(parseSensitive("app.users.phone", "mysql")).toBeNull();
    expect(parseSensitive("email", "sqlite")).toBeNull();
    expect(parseSensitive("users..x", "postgres")).toBeNull();
  });
  it("reads MongoDB field paths and Redis patterns", () => {
    expect(parseSensitive("users.profile.phone", "mongodb")).toEqual({ table: "users", name: "profile.phone" });
    expect(parseSensitive("users", "mongodb")).toBeNull();
    expect(parseSensitive("session:*", "redis")).toEqual({ table: "", name: "session:*" });
    expect(parseSensitive("  ", "redis")).toBeNull();
  });
});

describe("sensitive items", () => {
  it("print and compare", () => {
    expect(sensitiveText({ schema: "app", table: "users", name: "phone" }, "postgres")).toBe("app.users.phone");
    expect(sensitiveText({ database: "3", table: "", name: "token:*" }, "redis")).toBe("db3 · token:*");
    expect(dismissKey({ table: "users", name: "email" })).toBe("users.email");
    expect(sameSensitive({ table: "a", name: "b" }, { table: "a", name: "b", database: undefined })).toBe(true);
    expect(sameSensitive({ table: "a", name: "b" }, { table: "a", name: "b", database: "x" })).toBe(false);
  });
});

describe("time", () => {
  it("counts down to the 2-minute limit", () => {
    expect(countdown(120_000, 0)).toBe("2:00");
    expect(countdown(65_000, 0)).toBe("1:05");
    expect(countdown(100, 0)).toBe("0:01");
    expect(countdown(0, 5000)).toBe("0:00");
  });
  it("says how long ago", () => {
    expect(ago(1000, 2000)).toBe("刚刚");
    expect(ago(0, 30_000)).toBe("30 秒前");
    expect(ago(0, 5 * 60_000)).toBe("5 分钟前");
    expect(ago(0, 3 * 3600_000)).toBe("3 小时前");
  });
});

describe("activity", () => {
  const a: Activity = {
    id: 1,
    at: 0,
    client: "claude-code",
    connId: "c",
    connName: "dev",
    kind: "postgres",
    database: null,
    tool: "request_write",
    statement: "DELETE FROM t",
    outcome: "ok",
    rows: 1,
    elapsedMs: 3,
    decision: "edited",
    finalStatement: "DELETE FROM t WHERE id = 1",
    message: null,
  };
  it("shows the statement that ran", () => {
    expect(shownStatement(a)).toBe("DELETE FROM t WHERE id = 1");
    expect(shownStatement({ ...a, finalStatement: null })).toBe("DELETE FROM t");
  });
  it("labels tools, decisions and editors", () => {
    expect(toolLabel("run_query")).toBe("查询");
    expect(toolLabel("something_new")).toBe("something_new");
    expect(decisionLabel("expired")).toBe("超时未答复");
    expect(editorTarget("mongodb")).toBe("mongo");
    expect(editorTarget("redis")).toBe("redis");
    expect(editorTarget("sqlite")).toBe("query");
    expect(editorTarget(null)).toBeNull();
  });
});

// An account made before 2.0.0 lacks only SHOW VIEW: the status bar and the connection's AI Agent
// page said marks or tables had changed. Only SHOW VIEW to change is said as it is.
describe("syncReason", () => {
  it("says when only SHOW VIEW is missing, and the usual reason otherwise (zh)", () => {
    setDict("zh", zh);
    expect(syncReason({ changes: 1, showViewOnly: "missing" })).toBe("这个账号缺一项权限 SHOW VIEW（只用来看视图是怎么写的），同步一次就好；表和敏感列都没有变。");
    expect(syncReason({ changes: 1, showViewOnly: "missing" }, "walk")).toBe("walk：这个账号缺一项权限 SHOW VIEW（只用来看视图是怎么写的），同步一次就好；表和敏感列都没有变");
    expect(syncReason({ changes: 2, showViewOnly: "changed" }, "walk")).toBe("walk：这个账号的 SHOW VIEW 权限（只用来看视图是怎么写的）和该有的不一样，同步一次就好；表和敏感列都没有变");
    expect(syncReason({ changes: 2, showViewOnly: "changed" })).toBe("这个账号的 SHOW VIEW 权限（只用来看视图是怎么写的）和该有的不一样，同步一次就好；表和敏感列都没有变。");
    expect(syncReason({ changes: 3 }, "walk")).toBe("walk：专用账号的权限需要同步（3 条语句），新表或新标记的敏感列还没生效");
    expect(syncReason({ changes: 3 })).toBe("专用账号的权限需要同步（3 条语句）：敏感列标记或库里的表变了。");
    for (const s of [syncReason({ changes: 1, showViewOnly: "missing" }), syncReason({ changes: 1, showViewOnly: "missing" }, "x")]) expect(s).not.toMatch(/\d\.\d/);
  });
  it("says when only SHOW VIEW is missing, and the usual reason otherwise (en)", () => {
    setDict("en", en as never);
    expect(syncReason({ changes: 1, showViewOnly: "missing" })).toBe("The agent account lacks one privilege, SHOW VIEW (only for seeing how views are written); syncing once adds it. Tables and sensitive columns haven’t changed.");
    expect(syncReason({ changes: 1, showViewOnly: "missing" }, "walk")).toBe("walk: the agent account lacks one privilege, SHOW VIEW (only for seeing how views are written); syncing once adds it. Tables and sensitive columns haven’t changed");
    expect(syncReason({ changes: 2, showViewOnly: "changed" }, "walk")).toBe("walk: the agent account’s SHOW VIEW privileges (only for seeing how views are written) aren’t as they should be; syncing once fixes them. Tables and sensitive columns haven’t changed");
    expect(syncReason({ changes: 1 }, "walk")).toBe("walk: the agent account’s privileges need syncing (1 statement); new tables or newly marked sensitive columns aren’t in effect yet");
    expect(syncReason({ changes: 2 })).toBe("The agent account’s privileges need syncing (2 statements): sensitive column marks or the database’s tables changed.");
    setDict("zh", zh);
  });
});
