// 1.15.1: a MySQL procedure that returns rows and then fails shows both, and the rows don't go on
// with the error (the AI's "fix this", copying it).
import { expect, it, vi } from "vitest";

import type { QueryResult } from "@/lib/types";

const set = (n: number, hasMore = false): QueryResult =>
  ({ columns: [{ name: "a", typeName: "int" }], rows: [[String(n)]], rowsAffected: null, elapsedMs: 5, hasMore, isQuery: true, message: null }) as unknown as QueryResult;

const tx = { status: "idle", statements: 0, startedAt: null, lost: false };
const ran: string[] = [];
vi.mock("@tauri-apps/api/core", async (original) => ({
  ...(await original<object>()),
  invoke: async (cmd: string, args: Record<string, unknown>) => {
    if (cmd === "open_session") return "s1";
    if (cmd === "settings_get") return { settings: null };
    if (cmd !== "execute") return null;
    ran.push(args.sql as string);
    if ((args.sql as string).startsWith("CALL"))
      throw { kind: "query", message: "boom", code: "1644 (45000)", data: { tx, results: [set(1), set(2, true)] } };
    return { results: [set(9)], tx };
  },
}));

it("the results before the error are shown next to it, and leave the error", async () => {
  const { useTabs, takePartial } = await import("./tabs");
  useTabs.getState().newQuery({ connId: "c1", sql: "" });
  const id = useTabs.getState().tabs[0].id;
  useTabs.setState((s) => ({ tabs: s.tabs.map((t) => ({ ...t, sessionId: "s1" }) as typeof t) }));
  const statements = ["SELECT 9", "CALL p()", "SELECT 8"].map((sql, i) => ({ sql, from: i * 10, to: i * 10 + sql.length }));
  await useTabs.getState().run(id, statements as never);
  const tab = useTabs.getState().tabs[0];
  if (tab.kind !== "query") throw new Error("query tab");
  expect(ran).toEqual(["SELECT 9", "CALL p()"]);
  expect(tab.results.map((r) => r.rows[0][0])).toEqual(["9", "1", "2"]);
  // Nothing more to load: the statement is over.
  expect(tab.results.every((r) => !r.hasMore)).toBe(true);
  expect(tab.activeResult).toBe(3);
  expect(tab.error?.message).toBe("boom");
  expect(tab.error?.data).toEqual({ tx });
  expect(tab.pending?.failed).toBe(1);

  const plain = { kind: "query" as const, message: "x" };
  expect(takePartial(plain)).toEqual({ err: plain, partial: [] });
});
