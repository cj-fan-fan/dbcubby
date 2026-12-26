import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { invoke as tauriInvoke } from "@tauri-apps/api/core";

import { invoke } from "./invoke";
import { NOT_KEPT } from "./notKept";
import { clearFailures, failedCommands, placeOf, reportFileName, SENT_MAX, sentOf } from "./report";

const mocked = vi.mocked(tauriInvoke);

beforeEach(() => {
  mocked.mockReset();
  clearFailures();
});

describe("invoke", () => {
  it("passes the call on as it was and returns its result", async () => {
    mocked.mockResolvedValue(42);
    await expect(invoke<number>("x", { a: 1 })).resolves.toBe(42);
    expect(mocked.mock.calls[0]).toEqual(["x", { a: 1 }]);
    await invoke("y");
    expect(mocked.mock.calls[1]).toEqual(["y"]);
    expect(failedCommands()).toEqual([]);
  });

  it("notes a failure and throws the same error on", async () => {
    const err = { kind: "query", code: "23505", message: "duplicate key value (email)=(a@b.c)", detail: "Key exists." };
    mocked.mockRejectedValue(err);
    await expect(invoke("table_save", { table: { database: "shop", schema: "public", name: "订单😀" } })).rejects.toBe(err);
    const [f] = failedCommands();
    expect(f).toMatchObject({ command: "table_save", kind: "query", code: "23505", place: "shop.public.订单😀" });
    expect(f.message).toBe("duplicate key value (email)=(a@b.c)\nKey exists.");
  });

  it("a failure thrown at once is thrown at once, and noted", () => {
    const err = new Error("boom");
    mocked.mockImplementation(() => {
      throw err;
    });
    expect(() => invoke("z")).toThrow(err);
    expect(failedCommands()[0]).toMatchObject({ command: "z", kind: "internal" });
  });

  it("leaves out questions, stops and its own commands; keeps 50", async () => {
    for (const code of ["BACKUP_DECISION", "PLACE_ASK", "CANCELLED", "CONNECTION_CHANGED"]) {
      mocked.mockRejectedValueOnce({ kind: "config", code, message: "?" });
      await invoke("q").catch(() => {});
    }
    mocked.mockRejectedValueOnce({ kind: "internal", message: "?" });
    await invoke("report_text").catch(() => {});
    expect(failedCommands()).toEqual([]);
    for (let i = 0; i < 60; i++) {
      mocked.mockRejectedValueOnce({ kind: "query", message: `m${i}` });
      await invoke(`c${i}`).catch(() => {});
    }
    const list = failedCommands();
    expect(list).toHaveLength(50);
    expect(list[0].command).toBe("c59");
  });
});

// 1.17.0 (second blocking issue): what a command sent is kept for the backend's password check
// (never shown); a value named like a password is taken out of the error text here.
describe("what was sent", () => {
  it("keeps the arguments' texts; an error repeating a password isn't kept at all", async () => {
    mocked.mockRejectedValueOnce({ kind: "connection", message: "auth failed for hunter2xy", detail: "near \"hunter2xy\"" });
    await invoke("test_connection", { config: { host: "h", user: "u", sshPassword: "hunter2xy", nested: [{ sql: "SELECT 1" }] } }).catch(() => {});
    const [f] = failedCommands();
    // 1.17.0, all or nothing: not hidden in part ("auth failed for ***"), not kept.
    expect(f.message).toBe(NOT_KEPT);
    expect(f.unchecked).toBe(true);
    expect(JSON.stringify(f)).not.toContain("hunter2xy");
    // The password not repeated: the error kept as written, the password itself not among the texts.
    mocked.mockRejectedValueOnce({ kind: "connection", message: "password authentication failed for user \"u\"" });
    await invoke("test_connection", { config: { host: "h", user: "u", password: "hunter2xy", nested: [{ sql: "SELECT 1" }] } }).catch(() => {});
    const [g] = failedCommands();
    expect(g.message).toBe("password authentication failed for user \"u\"");
    expect(g.sent).toEqual(["h", "u", "SELECT 1"]);
    expect(g.unchecked).toBe(false);
    mocked.mockRejectedValueOnce({ kind: "query", message: "syntax error at or near \"hunter2\"" });
    await invoke("execute", { connId: "c", sql: "ALTER ROLE x WITH PASSWORD hunter2 -- \u5ba2\u6237\ud83d\ude00" }).catch(() => {});
    expect(failedCommands()[0].sent).toEqual(["c", "ALTER ROLE x WITH PASSWORD hunter2 -- \u5ba2\u6237\ud83d\ude00"]);
  });

  it("a password too short to take out, or too much to keep: not checked, so not attached", async () => {
    mocked.mockRejectedValueOnce({ kind: "connection", message: "bad pw" });
    await invoke("connect", { password: "pw", host: "h" }).catch(() => {});
    expect(failedCommands()[0]).toMatchObject({ unchecked: true, sent: [] });
    mocked.mockRejectedValueOnce({ kind: "query", message: "x" });
    await invoke("execute", { sql: "x".repeat(SENT_MAX + 1) }).catch(() => {});
    expect(failedCommands()[0]).toMatchObject({ unchecked: true, sent: [] });
    expect(sentOf({ rows: Array.from({ length: 20_000 }, () => 1) }).unchecked).toBe(true);
  });
});

describe("placeOf", () => {
  it("finds the database, schema and table one level deep", () => {
    expect(placeOf({ connId: "x", database: "客户库", collection: "orders" })).toBe("客户库.orders");
    expect(placeOf({ req: { database: "d", table: "t" } })).toBe("d.t");
    expect(placeOf({ connId: "x", sql: "select 1" })).toBeUndefined();
    expect(placeOf(null)).toBeUndefined();
    expect(placeOf(["a"])).toBeUndefined();
  });
});

describe("reportFileName", () => {
  it("is dated in local time", () => {
    expect(reportFileName("DBCubby", new Date(2026, 11, 18, 23, 59))).toBe("DBCubby-report-2026-12-18.txt");
  });
});

/** Every `.ts` / `.tsx` under `dir`. */
function sources(dir: string): string[] {
  return readdirSync(dir).flatMap((n) => {
    const p = join(dir, n);
    if (statSync(p).isDirectory()) return sources(p);
    return /\.tsx?$/.test(n) ? [p] : [];
  });
}

describe("every command goes through src/lib/invoke.ts", () => {
  it("nothing else imports Tauri's invoke", () => {
    const root = join(import.meta.dirname, "..");
    const direct = sources(root).filter((p) => {
      if (p.endsWith(join("lib", "invoke.ts")) || /\.test\.tsx?$/.test(p)) return false;
      const src = readFileSync(p, "utf8");
      return /import\s*\{[^}]*\binvoke\b[^}]*\}\s*from\s*"@tauri-apps\/api\/core"/.test(src);
    });
    expect(direct).toEqual([]);
  });
});
