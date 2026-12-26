// Shortcuts on Windows: the rule of src/lib/keys.ts is the one of src-tauri/src/menu.rs.
import fs from "node:fs";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { windowsKeys, windowsKeysIn, windowsKeysOf } from "./keys";

const menu = fs.readFileSync("src-tauri/src/menu.rs", "utf8").split("#[cfg(test)]")[0];

/** "CmdOrCtrl+Alt+Shift+M" (menu.rs) as the glyphs the front end writes. */
function glyphs(accel: string): string {
  const parts = accel.split("+");
  const key = parts.pop() ?? "";
  const has = (p: string) => parts.includes(p);
  const keys: Record<string, string> = { Enter: "↵", Backspace: "⌫", ArrowUp: "↑", ArrowDown: "↓" };
  return `${has("Ctrl") ? "⌃" : ""}${has("Alt") ? "⌥" : ""}${has("Shift") ? "⇧" : ""}${has("CmdOrCtrl") || has("Cmd") ? "⌘" : ""}${keys[key] ?? key}`;
}

/** menu.rs's accelerator, as the front end writes it on Windows. */
const shown = (win: string) => win.replace("ArrowUp", "↑").replace("ArrowDown", "↓");

/** `windows_accelerator` of menu.rs, read from its source. */
function rust(mac: string): string {
  const special = new Map([...menu.matchAll(/"([^"]+)" => return "([^"]+)"\.into\(\)/g)].map((m) => [m[1], m[2]]));
  const hit = special.get(mac);
  if (hit) return hit;
  for (const [from, to] of [["CmdOrCtrl+Alt+Shift+", "Shift+Alt+"], ["Ctrl+Cmd+", "Shift+Alt+"], ["CmdOrCtrl+Alt+", "Alt+"], ["CmdOrCtrl+", "Ctrl+"]]) {
    if (mac.startsWith(from)) return to + mac.slice(from.length);
  }
  return mac;
}

type Mods = { ctrl?: boolean; alt?: boolean; shift?: boolean; meta?: boolean };
const ev = (key: string, code: string, m: Mods = {}) => ({
  key, code, ctrlKey: !!m.ctrl, altKey: !!m.alt, shiftKey: !!m.shift, metaKey: !!m.meta,
}) as KeyboardEvent;

describe("the rule", () => {
  it("is the native menu's", () => {
    const macs = [...menu.matchAll(/Some\("((?:CmdOrCtrl|Ctrl)\+[^"]+)"\)/g)].map((m) => m[1]).filter((m) => m !== "Ctrl+Z" && m !== "Ctrl+Y");
    expect(macs.length).toBeGreaterThan(30);
    // The order the two prefixes are tried in, and nothing more, is written down twice.
    expect([...menu.matchAll(/strip_prefix\("([^"]+)"\)/g)].map((m) => m[1])).toEqual(["CmdOrCtrl+Alt+Shift+", "Ctrl+Cmd+", "CmdOrCtrl+Alt+", "CmdOrCtrl+"]);
    for (const m of macs) expect(windowsKeys(glyphs(m)), m).toBe(shown(rust(m)));
  });

  it("never gives Ctrl+Alt, which is AltGr", () => {
    for (const k of ["⌥⌘T", "⌃⌘C", "⌥⇧⌘M", "⌃⌥⌘X"]) expect(windowsKeys(k)).not.toContain("Ctrl+Alt");
  });

  it("rewrites shortcuts inside sentences", () => {
    const cases: [string, string][] = [
      ["新建查询 (⌘T)", "新建查询 (Ctrl+T)"],
      ["Zoom Out (⌘-)", "Zoom Out (Ctrl+-)"],
      ["Zoom In (⌘=)", "Zoom In (Ctrl+=)"],
      ["（⌥⌘B）或 ⌘K 里", "（Alt+B）或 Ctrl+K 里"],
      ["commit with ⌃⌘C, roll back", "commit with Shift+Alt+C, roll back"],
      ["(or hold ⌥) to", "(or hold Alt) to"],
      ["按住 ⌥ 拖动", "按住 Alt 拖动"],
      ["pinch or ⌘ + scroll", "pinch or Ctrl + scroll"],
      ["⌥-drag / ⌥⌘↑↓", "Alt-drag / Shift+Alt+↑↓"],
      ["(↵ to send, ⇧↵ for a new line)", "(Enter to send, Shift+Enter for a new line)"],
      ["Tab 切换 · ⌘↩ 执行", "Tab 切换 · Ctrl+Enter 执行"],
      ["⌘E / ⌃⌘E", "Ctrl+E / Shift+Alt+E"],
      ["⇧⌘↵", "Ctrl+Shift+Enter"],
      ["↑↓ 历史", "↑↓ 历史"],
      ["⌘,", "Ctrl+,"],
      ["press ⌘S, then", "press Ctrl+S, then"],
      ["⌘Z brings them back", "Ctrl+Z brings them back"],
      ["no keys: a, b; (c)", "no keys: a, b; (c)"],
    ];
    for (const [mac, win] of cases) expect(windowsKeysIn(mac)).toBe(win);
  });
});

describe("key events", () => {
  it("are written like the labels", () => {
    expect(windowsKeysOf(ev("t", "KeyT", { ctrl: true }))).toBe("Ctrl+T");
    expect(windowsKeysOf(ev("T", "KeyT", { ctrl: true, shift: true }))).toBe("Ctrl+Shift+T");
    expect(windowsKeysOf(ev("ArrowUp", "ArrowUp", { alt: true, shift: true }))).toBe("Shift+Alt+↑");
    expect(windowsKeysOf(ev("е", "KeyT", { ctrl: true }))).toBe("Ctrl+T"); // a Russian layout
    expect(windowsKeysOf(ev("a", "KeyA"))).toBeNull();
    expect(windowsKeysOf(ev("@", "KeyQ", { ctrl: true, alt: true }))).toBeNull(); // AltGr
    expect(windowsKeysOf(ev("l", "KeyL", { meta: true }))).toBeNull(); // Windows+L
  });
});

describe("on Windows", () => {
  beforeEach(() => {
    vi.resetModules();
    vi.stubGlobal("__DBC_PLATFORM__", "windows");
  });
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.resetModules();
  });

  it("every shortcut shown runs its command, and only one does", async () => {
    const { SHORTCUT_LABELS, shortcutFor } = await import("./commands");
    const seen = new Map<string, string>();
    for (const [id, label] of Object.entries(SHORTCUT_LABELS)) {
      if (id === "ai_ask") continue; // with "add row": the place decides
      expect(seen.get(label), `${label}: ${id}`).toBeUndefined();
      seen.set(label, id);
      const parts = label === "Ctrl+," ? ["Ctrl", ","] : label.split("+");
      const key = parts.pop() ?? "";
      const name: Record<string, string> = { "↑": "ArrowUp", "↓": "ArrowDown" };
      const e = ev(name[key] ?? (key.length === 1 ? key.toLowerCase() : key), /^[A-Z]$/.test(key) ? `Key${key}` : /^\d$/.test(key) ? `Digit${key}` : (name[key] ?? key), {
        ctrl: parts.includes("Ctrl"), alt: parts.includes("Alt"), shift: parts.includes("Shift"),
      });
      expect(shortcutFor(e), label).toBe(id);
    }
    expect(seen.get("Ctrl+H")).toBe("history");
    expect(seen.get("Ctrl+Delete")).toBe("delete_rows");
    expect(shortcutFor(ev("Backspace", "Backspace", { ctrl: true }))).toBe("delete_rows");
    expect(shortcutFor(ev("y", "KeyY", { ctrl: true }))).toBe("redo_edit");
    // Plain Delete never deletes a row; the ⌘ of a Mac means nothing.
    expect(shortcutFor(ev("Delete", "Delete"))).toBeNull();
    expect(shortcutFor(ev("t", "KeyT", { meta: true }))).toBeNull();
    for (const k of ["c", "x", "v", "a"]) expect(shortcutFor(ev(k, `Key${k.toUpperCase()}`, { ctrl: true })), k).toBeNull();
  });

  it("Ctrl is ⌘ and Alt is ⌥⌘, AltGr is neither", async () => {
    const { altCmd, cmd, onlyCmd } = await import("./keys");
    const ctrl = ev("s", "KeyS", { ctrl: true });
    const alt = ev("n", "KeyN", { alt: true });
    const altGr = ev("@", "KeyQ", { ctrl: true, alt: true });
    expect([cmd(ctrl), onlyCmd(ctrl), altCmd(ctrl)]).toEqual([true, true, false]);
    expect([cmd(alt), onlyCmd(alt), altCmd(alt)]).toEqual([false, false, true]);
    expect([cmd(altGr), onlyCmd(altGr), altCmd(altGr)]).toEqual([false, false, false]);
  });
});

it("on macOS the keys stay as they are", async () => {
  const { altCmd, cmd, keys, keysIn, onlyCmd } = await import("./keys");
  expect(keys("⌥⌘T")).toBe("⌥⌘T");
  expect(keysIn("新建查询 (⌘T)")).toBe("新建查询 (⌘T)");
  expect(cmd(ev("s", "KeyS", { ctrl: true }))).toBe(false);
  expect(onlyCmd(ev("s", "KeyS", { meta: true }))).toBe(true);
  expect(onlyCmd(ev("s", "KeyS", { meta: true, ctrl: true }))).toBe(false);
  expect(altCmd(ev("n", "KeyN", { meta: true, alt: true }))).toBe(true);
});
