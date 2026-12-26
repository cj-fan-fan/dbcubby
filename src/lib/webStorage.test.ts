// 1.18.0 (#8 of the release report): the web view's storage is emptied by its own means and
// everything put back, without losing what is written meanwhile.
import { beforeEach, expect, it, vi } from "vitest";

let onClear: () => Promise<boolean>;
let cleared = 0;
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string) => {
    if (cmd !== "web_storage_clear") throw new Error(cmd);
    cleared++;
    return onClear();
  }),
}));

import { REWRITTEN, rewriteStorage } from "./webStorage";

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

let s: MemStorage;
const entries = () => Object.fromEntries([...s.m].filter(([k]) => k !== REWRITTEN));
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

beforeEach(() => {
  cleared = 0;
  s = new MemStorage();
  s.setItem("redis-history:c1", '["GET a"]');
  s.setItem("explain-timeout", "30000");
  onClear = async () => {
    s.clear();
    return true;
  };
});

it("empties the storage once and puts everything back", async () => {
  const before = entries();
  expect(await rewriteStorage(false, s, 1)).toBe(true);
  expect(entries()).toEqual(before);
  expect(s.getItem(REWRITTEN)).not.toBeNull();
  expect(await rewriteStorage(false, s, 1)).toBe(false);
  expect(cleared).toBe(1);
  // An older version kept passwords again in between, and they were just taken out.
  expect(await rewriteStorage(true, s, 1)).toBe(true);
  expect(cleared).toBe(2);
  expect(entries()).toEqual(before);
});

it("keeps what is written or removed while the storage is emptied", async () => {
  onClear = async () => {
    await sleep(5);
    s.setItem("redis-history:c1", '["GET a","GET b"]');
    s.setItem("chart-background", "white");
    s.removeItem("explain-timeout");
    await sleep(5);
    s.clear();
    return true;
  };
  expect(await rewriteStorage(false, s, 1)).toBe(true);
  expect(entries()).toEqual({ "redis-history:c1": '["GET a","GET b"]', "chart-background": "white" });
});

it("notices when the page hears of it late", async () => {
  onClear = async () => {
    setTimeout(() => s.clear(), 15);
    return true;
  };
  const before = entries();
  expect(await rewriteStorage(false, s, 20)).toBe(true);
  await sleep(20);
  expect(entries()).toEqual(before);
});

it("is not marked as done when the web view didn’t do it, or not everything is back", async () => {
  const before = entries();
  onClear = async () => {
    throw new Error("no such command");
  };
  expect(await rewriteStorage(false, s, 1)).toBe(false);
  onClear = async () => false;
  expect(await rewriteStorage(false, s, 1)).toBe(false);
  expect([entries(), s.getItem(REWRITTEN)]).toEqual([before, null]);
  // Another storage keeps losing one entry.
  const timer = setInterval(() => s.m.delete("explain-timeout"), 1);
  onClear = async () => true;
  expect(await rewriteStorage(false, s, 8)).toBe(false);
  clearInterval(timer);
  expect(s.getItem(REWRITTEN)).toBeNull();
});

it("leaves the storage’s methods as they were, and other storages alone", async () => {
  const { setItem, removeItem } = MemStorage.prototype;
  const other = new MemStorage();
  onClear = async () => {
    other.setItem("ui-language", "zh");
    s.clear();
    return true;
  };
  await rewriteStorage(false, s, 1);
  expect(entries()).not.toHaveProperty("ui-language");
  expect([MemStorage.prototype.setItem, MemStorage.prototype.removeItem]).toEqual([setItem, removeItem]);
});
