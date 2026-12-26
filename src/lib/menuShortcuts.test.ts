// 1.17.0: every shortcut the Windows ☰ menu shows works. That menu only shows its keys (they
// aren't registered as accelerators), so each one has to be known to the web view's key handling;
// in 1.16.0 Ctrl+Q, Ctrl+Shift+W and F11 weren't. The shortcuts are read from menu.rs itself and
// turned into Windows' keys by the rule of `windows_accelerator` there.
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { afterAll, describe, expect, it, vi } from "vitest";

const g = globalThis as { __DBC_PLATFORM__?: string };

afterAll(() => {
  delete g.__DBC_PLATFORM__;
  vi.resetModules();
});

/** `windows_accelerator` of menu.rs (src-tauri/src/menu.rs), with keys as the web view names them. */
function windowsAccelerator(mac: string): string {
  const special: Record<string, string> = {
    "CmdOrCtrl+Y": "Ctrl+H",
    "CmdOrCtrl+Backspace": "Ctrl+Delete",
    "CmdOrCtrl+Alt+ArrowUp": "Shift+Alt+ArrowUp",
    "CmdOrCtrl+Alt+ArrowDown": "Shift+Alt+ArrowDown",
    "Ctrl+G": "Shift+Alt+G",
  };
  let win = special[mac];
  if (!win) {
    const k = (p: string) => (mac.startsWith(p) ? mac.slice(p.length) : null);
    const both = k("CmdOrCtrl+Alt+Shift+") ?? k("Ctrl+Cmd+");
    const alt = k("CmdOrCtrl+Alt+");
    const ctrl = k("CmdOrCtrl+");
    win = both !== null ? `Shift+Alt+${both}` : alt !== null ? `Alt+${alt}` : ctrl !== null ? `Ctrl+${ctrl}` : mac;
  }
  return win.replace("ArrowUp", "↑").replace("ArrowDown", "↓");
}

/** The menu's items with a shortcut: `[id, shortcut]`, the Windows one where it has its own. */
function menuShortcuts(): [string, string][] {
  const src = readFileSync(join(process.cwd(), "src-tauri/src/menu.rs"), "utf8").split("#[cfg(test)]")[0];
  const out: [string, string][] = [];
  // item("id", label, Some("keys"))? and CheckMenuItem::with_id(app, "id", …, Some(if WINDOWS { "keys" } …))?:
  // each call up to its `)?`.
  for (const m of src.matchAll(/(?:item\(\s*|with_id\(\s*app,\s*)"([a-z_]+)",/g)) {
    const call = src.slice(m.index, src.indexOf(")?", m.index));
    const keys = /Some\((?:if WINDOWS \{ )?"([^"]+)"/.exec(call);
    if (keys) out.push([m[1], keys[1]]);
  }
  return out;
}

/** The web view's command for a menu item: the same id, except undo / redo (the table's). */
const COMMAND_OF: Record<string, string> = { edit_undo: "undo_edit", edit_redo: "redo_edit" };

describe("Windows: every shortcut of the menu", () => {
  it("is run by the web view", async () => {
    g.__DBC_PLATFORM__ = "windows";
    vi.resetModules();
    const { windowsCommandOf } = await import("./commands");
    const items = menuShortcuts();
    expect(items.length).toBeGreaterThan(45);
    // The three 1.16.0 missed are among them.
    expect(items).toContainEqual(["quit", "CmdOrCtrl+Q"]);
    expect(items).toContainEqual(["close_window", "CmdOrCtrl+Shift+W"]);
    expect(items).toContainEqual(["fullscreen", "F11"]);
    const wrong: string[] = [];
    for (const [id, mac] of items) {
      const keys = windowsAccelerator(mac);
      const got = windowsCommandOf(keys);
      if (got !== (COMMAND_OF[id] ?? id)) wrong.push(`${id}: ${keys} runs ${got}`);
    }
    expect(wrong).toEqual([]);
  });

  it("reads keys as the menu writes them", async () => {
    g.__DBC_PLATFORM__ = "windows";
    vi.resetModules();
    const { shortcutFor } = await import("./commands");
    const ev = (key: string, code: string, mods: Partial<KeyboardEvent> = {}) =>
      ({ key, code, ctrlKey: false, altKey: false, shiftKey: false, metaKey: false, ...mods }) as KeyboardEvent;
    expect(shortcutFor(ev("q", "KeyQ", { ctrlKey: true }))).toBe("quit");
    expect(shortcutFor(ev("W", "KeyW", { ctrlKey: true, shiftKey: true }))).toBe("close_window");
    expect(shortcutFor(ev("w", "KeyW", { ctrlKey: true }))).toBe("close_tab");
    expect(shortcutFor(ev("F11", "F11"))).toBe("fullscreen");
    expect(shortcutFor(ev("F11", "F11", { shiftKey: true }))).toBe(null);
    // A Russian layout: the key's place counts.
    expect(shortcutFor(ev("й", "KeyQ", { ctrlKey: true }))).toBe("quit");
    // Ctrl+Alt is AltGr: never a shortcut.
    expect(shortcutFor(ev("q", "KeyQ", { ctrlKey: true, altKey: true }))).toBe(null);
  });

  it("macOS keeps ⌘Q and ⇧⌘W in its menu bar", async () => {
    delete g.__DBC_PLATFORM__;
    vi.resetModules();
    const { shortcutFor } = await import("./commands");
    const ev = (key: string, code: string, mods: Partial<KeyboardEvent> = {}) =>
      ({ key, code, ctrlKey: false, altKey: false, shiftKey: false, metaKey: false, ...mods }) as KeyboardEvent;
    expect(shortcutFor(ev("q", "KeyQ", { metaKey: true }))).toBe(null);
    expect(shortcutFor(ev("w", "KeyW", { metaKey: true, shiftKey: true }))).toBe(null);
    expect(shortcutFor(ev("F11", "F11"))).toBe(null);
  });
});
