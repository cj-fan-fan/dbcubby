import { describe, expect, it } from "vitest";

import {
  DEFAULT_PREFS,
  filterSessions,
  formatElapsed,
  formatMicros,
  formatRate,
  isLong,
  killChoices,
  killMessage,
  lockChains,
  normalizePrefs,
  ownLabel,
  rates,
  type SessionRow,
  type Snapshot,
  sortSessions,
  statementText,
} from "./serverStatus";

function row(id: string, p: Partial<SessionRow> = {}): SessionRow {
  return {
    id,
    user: "app",
    database: "shop",
    client: null,
    app: null,
    state: "active",
    idle: false,
    wait: null,
    lockWait: false,
    runningMs: null,
    xactMs: null,
    connMs: null,
    idleMs: null,
    query: null,
    command: null,
    blockedBy: [],
    system: false,
    ...p,
  };
}

function snap(at: number, counters: [string, number][]): Snapshot {
  return {
    at,
    tookMs: 1,
    sessions: [],
    locks: [],
    metrics: [],
    counters: counters.map(([key, value]) => ({ key, label: key, value })),
    slowlog: [],
    notices: [],
    lockChain: true,
  };
}

describe("rates", () => {
  it("turns two refreshes into per-second numbers", () => {
    const r = rates(snap(1000, [["xacts", 100], ["writes", 50]]), snap(3000, [["xacts", 300], ["writes", 40]]));
    expect(r).toEqual([{ key: "xacts", label: "xacts", perSec: 100 }]);
    expect(rates(null, snap(1, []))).toEqual([]);
    expect(formatRate(1234.4, "xacts")).toBe("1,234");
    expect(formatRate(12.34, "xacts")).toBe("12.3");
    expect(formatRate(0.5, "ops")).toBe("0.5");
    expect(formatRate(0, "ops")).toBe("0");
    expect(formatRate(2048, "bytesSent")).toBe("2.0 KB/s");
  });
});

describe("sessions", () => {
  const rows = [
    row("1", { runningMs: 12_000, query: "select pg_sleep(60)" }),
    row("2", { idle: true, state: "idle" }),
    row("3", { idle: true, state: "idle in transaction", xactMs: 5000 }),
    row("4", { system: true, idle: true, state: "autovacuum launcher" }),
    row("5", { database: "crm", runningMs: 300, query: "update t" }),
    row("6", { idle: true, state: "idle" }),
  ];

  it("hides idle and system sessions, keeps blockers and transactions", () => {
    const shown = filterSessions(rows, { hideIdle: true, showSystem: false, database: null, search: "" }, [{ waiting: "5", blocking: "6", lock: null, object: null }]);
    expect(shown.map((r) => r.id)).toEqual(["1", "3", "5", "6"]);
    expect(filterSessions(rows, { hideIdle: false, showSystem: true, database: "crm", search: "" }).map((r) => r.id)).toEqual(["5"]);
    expect(filterSessions(rows, { hideIdle: false, showSystem: false, database: null, search: "PG_SLEEP" }).map((r) => r.id)).toEqual(["1"]);
  });

  it("sorts with empty values last", () => {
    expect(sortSessions(rows, { key: "running", desc: true }).map((r) => r.id).slice(0, 3)).toEqual(["1", "5", "2"]);
    expect(sortSessions(rows, { key: "running", desc: false }).map((r) => r.id).slice(0, 2)).toEqual(["5", "1"]);
    expect(sortSessions([row("10"), row("9")], { key: "id", desc: false }).map((r) => r.id)).toEqual(["9", "10"]);
    expect(sortSessions(rows, { key: "database", desc: false })[0].id).toBe("5");
  });

  it("marks long statements", () => {
    expect(isLong(rows[0], 10)).toBe(true);
    expect(isLong(rows[0], 15)).toBe(false);
    expect(isLong(rows[1], 0.001)).toBe(false);
  });
});

describe("lock chains", () => {
  it("puts head blockers first with everything behind them", () => {
    const rows = [row("1"), row("2"), row("3"), row("4"), row("7"), row("8")];
    const locks = [
      { waiting: "2", blocking: "1", lock: "transactionid ShareLock", object: "事务 9" },
      { waiting: "3", blocking: "2", lock: "relation AccessExclusiveLock", object: "t" },
      { waiting: "4", blocking: "1", lock: null, object: null },
      { waiting: "8", blocking: "7", lock: null, object: null },
    ];
    const c = lockChains(locks, rows);
    expect(c.map((n) => [n.id, n.depth])).toEqual([
      ["1", 0],
      ["2", 1],
      ["3", 2],
      ["4", 1],
      ["7", 0],
      ["8", 1],
    ]);
    expect(c[0].behind).toBe(3);
    expect(c[1].wait?.lock).toBe("transactionid ShareLock");
  });

  it("shows a deadlock cycle once, marked", () => {
    const c = lockChains(
      [
        { waiting: "1", blocking: "2", lock: null, object: null },
        { waiting: "2", blocking: "1", lock: null, object: null },
      ],
      [row("1"), row("2")],
    );
    expect(c.map((n) => [n.id, n.depth, n.cycle])).toEqual([
      ["2", 0, false],
      ["1", 1, false],
      ["2", 2, true],
    ]);
  });
});

describe("ending", () => {
  it("offers what each server can do", () => {
    expect(killChoices("postgres", row("1"))).toMatchObject({ query: true, session: true, reason: null });
    expect(killChoices("mysql", row("1", { idle: true }))).toMatchObject({ query: false, session: true });
    expect(killChoices("mongodb", row("1"))).toMatchObject({ query: true, session: false, queryLabel: "结束操作" });
    expect(killChoices("redis", row("1"))).toMatchObject({ query: false, session: true, sessionLabel: "断开客户端" });
    const meta = killChoices("postgres", row("1", { own: { role: "meta" } }));
    expect(meta.query || meta.session).toBe(false);
    expect(meta.reason).toContain("元数据");
    expect(killChoices("mongodb", row("1", { own: { role: "app" } })).query).toBe(false);
    expect(killChoices("postgres", row("1", { system: true })).session).toBe(false);
    expect(killChoices("postgres", row("1", { own: { role: "session", sessionId: "s" } })).session).toBe(true);
  });

  it("says what will happen", () => {
    expect(killMessage("postgres", row("42", { client: "10.0.0.1:5000" }), "query")).toContain("取消进程 42（app · 10.0.0.1:5000）正在执行的语句");
    expect(killMessage("mysql", row("7", { own: { role: "session", sessionId: "s" } }), "session")).toContain("本应用一个标签页");
    expect(killMessage("redis", row("3", { user: null }), "session")).toMatch(/^断开客户端 3？/);
  });
});

describe("formatting", () => {
  it("elapsed times", () => {
    expect(formatElapsed(null)).toBe("");
    expect(formatElapsed(850)).toBe("850 ms");
    expect(formatElapsed(12_345)).toBe("12 秒");
    expect(formatElapsed(3_400)).toBe("3.4 秒");
    expect(formatElapsed(185_000)).toBe("3 分 05 秒");
    expect(formatElapsed(2 * 3600_000 + 3 * 60_000)).toBe("2 小时 03 分");
    expect(formatElapsed(28 * 3600_000)).toBe("1 天 4 小时");
  });

  it("slow-log microseconds", () => {
    expect(formatMicros(37)).toBe("37 µs");
    expect(formatMicros(2_450)).toBe("2.5 ms");
    expect(formatMicros(120_000)).toBe("120 ms");
    expect(formatMicros(3_400_000)).toBe("3.4 秒");
  });

  it("own connections and statements", () => {
    expect(ownLabel({ role: "meta" }, () => null)).toBe("本应用 · 元数据");
    expect(ownLabel({ role: "session", sessionId: "s1" }, (s) => (s === "s1" ? "查询 2" : null))).toBe("本应用 · 查询 2");
    expect(ownLabel({ role: "session", sessionId: "gone" }, () => null)).toBe("本应用 · 标签页");
    expect(statementText("mongodb", row("1", { query: '{"find":"orders"}' }))).toBe('db.runCommand({"find":"orders"})');
    expect(statementText("postgres", row("1", { query: "select 1" }))).toBe("select 1");
    expect(statementText("redis", row("1"))).toBeNull();
  });

  it("preferences fall back to defaults", () => {
    expect(normalizePrefs({})).toEqual(DEFAULT_PREFS);
    expect(normalizePrefs({ refreshMs: 3000, longSecs: -1 })).toEqual(DEFAULT_PREFS);
    expect(normalizePrefs({ refreshMs: 2000, longSecs: 30, hideIdle: false })).toEqual({ ...DEFAULT_PREFS, refreshMs: 2000, longSecs: 30, hideIdle: false });
  });
});
