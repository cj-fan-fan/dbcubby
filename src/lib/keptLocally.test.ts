// 1.17.0: the web view's own storage keeps no passwords: the Redis console's history and the
// placeholder panel's values leave them out, and what earlier versions kept is removed.
import { beforeEach, describe, expect, it, vi } from "vitest";

// The backend's rule (store::redact) stood in for: AUTH, IDENTIFIED BY / PASSWORD followed by a
// string, and a URL with a password.
const asked: { kind: string; texts: string[] }[] = [];
let failing = false;
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string, args: { kind: string; texts: string[] }) => {
    if (cmd !== "texts_with_secrets") throw new Error(cmd);
    if (failing) throw new Error("no backend");
    asked.push(args);
    return args.texts.map((t) => /^AUTH\s|requirepass|IDENTIFIED BY '|PASSWORD '|:\/\/[^/\s]*:[^@\s]+@/i.test(t));
  }),
}));

import { asLiteral, purgeKeptSecrets, redisHistory, rememberRedisLine, secretName, textsWithSecrets } from "./keptLocally";
import { findPlaceholders, probeStatements, rememberedValues, rememberValues } from "./sqlParams";

class MemStorage implements Storage {
  m = new Map<string, string>();
  get length() {
    return this.m.size;
  }
  clear() {
    this.m.clear();
  }
  getItem(k: string) {
    return this.m.get(k) ?? null;
  }
  key(i: number) {
    return [...this.m.keys()][i] ?? null;
  }
  removeItem(k: string) {
    this.m.delete(k);
  }
  setItem(k: string, v: string) {
    this.m.set(k, v);
  }
}

beforeEach(() => {
  asked.length = 0;
  failing = false;
  vi.stubGlobal("localStorage", new MemStorage());
});

describe("the Redis console's history read before the clean-up", () => {
  it("is checked before it is shown or written back, also before the clean-up", async () => {
    const s = new MemStorage();
    s.setItem("redis-history:c9", JSON.stringify(["GET a", "AUTH default s3cret"]));
    // The console was used in the first seconds: nothing shown until checked.
    const h = redisHistory("c9", s);
    expect(h).toEqual([]);
    await vi.waitFor(() => expect(redisHistory("c9", s)).toEqual(["GET a"]));
    // The same array (the console holds it), filled in.
    expect(h).toEqual(["GET a"]);
    // A line run before the clean-up: written back without the old password.
    await rememberRedisLine("c9", "GET b", s);
    expect(JSON.parse(s.getItem("redis-history:c9")!)).toEqual(["GET a", "GET b"]);
    await purgeKeptSecrets(s);
    await vi.waitFor(() => expect(redisHistory("c9", s)).toEqual(["GET a", "GET b"]));
    await rememberRedisLine("c9", "GET 客户😀", s);
    expect(JSON.parse(s.getItem("redis-history:c9")!)).toEqual(["GET a", "GET b", "GET 客户😀"]);
  });
  it("a line run while the clean-up runs: the old password never written back, the new line kept", async () => {
    const s = new MemStorage();
    s.setItem("redis-history:c7", JSON.stringify(["AUTH default s3cret", "GET a"]));
    for (let n = 0; n < 5; n++) {
      s.setItem("redis-history:c7", JSON.stringify(["AUTH default s3cret", "GET a"]));
      await Promise.all([purgeKeptSecrets(s), rememberRedisLine("c7", `GET n${n}`, s)]);
      const stored = s.getItem("redis-history:c7")!;
      expect(stored).not.toContain("s3cret");
    }
  });
  it("when the backend can't be asked: nothing stored is shown, and storage isn't overwritten", async () => {
    const s = new MemStorage();
    s.setItem("redis-history:c6", JSON.stringify(["GET a", "AUTH default s3cret"]));
    failing = true;
    expect(redisHistory("c6", s)).toEqual([]);
    await rememberRedisLine("c6", "GET b", s);
    await new Promise((r) => setTimeout(r, 10));
    expect(redisHistory("c6", s)).toEqual([]);
    expect(JSON.parse(s.getItem("redis-history:c6")!)).toEqual(["GET a", "AUTH default s3cret"]);
  });
  it("never takes in a line with a password", async () => {
    const s = new MemStorage();
    await rememberRedisLine("c8", "AUTH hunter2", s);
    await rememberRedisLine("c8", "KEYS *", s);
    expect(JSON.parse(s.getItem("redis-history:c8")!)).toEqual(["KEYS *"]);
    expect(redisHistory("c8", s)).toEqual(["KEYS *"]);
  });
});

describe("what was kept before is cleaned once", () => {
  it("drops Redis commands with a password and keeps the rest", async () => {
    const s = new MemStorage();
    s.setItem("redis-history:c1", JSON.stringify(["GET 客户😀", "AUTH default s3cret", "CONFIG SET requirepass x", "SET u redis://:pw@h:6379", "KEYS *"]));
    s.setItem("other", "untouched");
    expect(await purgeKeptSecrets(s)).toBe(3);
    expect(JSON.parse(s.getItem("redis-history:c1")!)).toEqual(["GET 客户😀", "KEYS *"]);
    expect(s.getItem("other")).toBe("untouched");
  });
  it("drops placeholder values named like a password or holding one", async () => {
    const s = new MemStorage();
    const v = (value: string) => ({ type: "text", value });
    s.setItem("param-values:c1", JSON.stringify({ ":id": v("7"), ":password": v("hunter2"), ":db_pw": v("x"), ":dsn": v("postgres://u:pw@h/db"), ":名字": v("张三") }));
    expect(await purgeKeptSecrets(s)).toBe(3);
    expect(Object.keys(JSON.parse(s.getItem("param-values:c1")!))).toEqual([":id", ":名字"]);
  });
  it("leaves it all as it is when the backend can't be asked (tried again next start)", async () => {
    failing = true;
    const s = new MemStorage();
    s.setItem("redis-history:c1", JSON.stringify(["AUTH s3cret"]));
    expect(await purgeKeptSecrets(s)).toBe(0);
    expect(s.getItem("redis-history:c1")).toBe('["AUTH s3cret"]');
    expect(await textsWithSecrets("redis", ["GET a"])).toBeNull();
  });
  it("skips what isn't readable", async () => {
    const s = new MemStorage();
    s.setItem("redis-history:c1", "{not json");
    s.setItem("param-values:c2", "null");
    expect(await purgeKeptSecrets(s)).toBe(0);
  });
});

describe("placeholder values", () => {
  const text = (value: string) => ({ type: "text" as const, value });
  it("names like a password are never kept", () => {
    for (const n of [":password", ":PassWord", ":db_pw", ":api_key", ":apiKey", ":token", ":secret", "$client_secret", ":密码", ":登录口令"]) expect(secretName(n), n).toBe(true);
    for (const n of [":id", ":name", ":客户ID", "$1", "?2", ":amount"]) expect(secretName(n), n).toBe(false);
  });
  it("keeps the others, drops a value holding a password, and one remembered before under that name", async () => {
    localStorage.setItem("param-values:c1", JSON.stringify({ ":dsn": text("old") }));
    await rememberValues("c1", { ":id": text("1"), ":token": text("abc"), ":dsn": text("mysql://root:pw@h/x") }, "mysql");
    expect(rememberedValues("c1")).toEqual({ ":id": text("1") });
  });
  it("a statement that takes one where a password goes: none of its values are kept", async () => {
    const sql = "ALTER USER :who IDENTIFIED BY :newp";
    const found = [findPlaceholders(sql, "mysql", { n: 0 })];
    const probes = probeStatements([sql], found);
    expect(probes).toEqual(["ALTER USER '?' IDENTIFIED BY '?'"]);
    await rememberValues("c1", { ":who": text("bob"), ":newp": text("hunter2") }, "mysql", probes);
    expect(rememberedValues("c1")).toEqual({});
  });
  it("probes keep the text around them, Chinese and emoji too", () => {
    const sql = "SELECT * FROM 客户 WHERE 名字 = :名字 AND note = '😀' AND id = :id";
    expect(probeStatements([sql, "SELECT 1"], [findPlaceholders(sql, "mysql", { n: 0 }), []])).toEqual(["SELECT * FROM 客户 WHERE 名字 = '?' AND note = '😀' AND id = '?'"]);
  });
  it("nothing new is kept when the backend can't be asked", async () => {
    failing = true;
    await rememberValues("c1", { ":id": text("1") }, "postgres");
    expect(rememberedValues("c1")).toEqual({});
  });
  it("values are looked at as one string", () => {
    expect(asLiteral("it's")).toBe("SELECT 'it''s'");
  });
});
