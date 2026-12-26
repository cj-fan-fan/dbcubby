// Shortcuts. The source writes all of them the macOS way ("⌥⌘T"); on Windows this file turns
// them into Windows' keys, in labels, in sentences and when reading key events.
//
// The rule (the same as `windows_accelerator` in src-tauri/src/menu.rs; keys.test.ts compares
// them): ⌘X → Ctrl+X, ⇧⌘X → Ctrl+Shift+X, ⌥⌘X → Alt+X, ⌃⌘X and ⌥⇧⌘X → Shift+Alt+X. Never
// Ctrl+Alt: that is AltGr, which types characters on many keyboards. In the order the ☰ menu
// writes them (Ctrl, Shift, Alt: the menu library's; 1.18.0, the page had Alt+Shift).
import { WINDOWS } from "@/lib/platform";

/** The ones the rule doesn't give: taken on Windows, or of another habit there. */
const SPECIAL: Record<string, string> = {
  "⌘Y": "Ctrl+H",
  "⌘⌫": "Ctrl+Delete",
  "⌥⌘↑": "Shift+Alt+↑",
  "⌥⌘↓": "Shift+Alt+↓",
  "⌃G": "Shift+Alt+G",
};

const NAMES: Record<string, string> = { "↵": "Enter", "↩": "Enter", "⏎": "Enter", "⌫": "Delete" };

/** A shortcut written the macOS way, as Windows writes it. */
export function windowsKeys(mac: string): string {
  if (SPECIAL[mac]) return SPECIAL[mac];
  const m = /^([⌃⌥⇧⌘]*)(.*)$/su.exec(mac);
  const mods = m?.[1] ?? "";
  const key = NAMES[m?.[2] ?? ""] ?? m?.[2] ?? "";
  const has = (g: string) => mods.includes(g);
  let win: string[];
  if (!has("⌘")) win = [has("⌃") && "Ctrl", has("⇧") && "Shift", has("⌥") && "Alt"].filter((x): x is string => !!x);
  else if (has("⌃") || (has("⌥") && has("⇧"))) win = ["Shift", "Alt"];
  else if (has("⌥")) win = ["Alt"];
  else win = has("⇧") ? ["Ctrl", "Shift"] : ["Ctrl"];
  return [...win, key].filter(Boolean).join("+");
}

/** A shortcut as this system writes it. */
export const keys: (mac: string) => string = WINDOWS ? windowsKeys : (mac) => mac;

/** Text with shortcuts in it, all written Windows' way. */
export function windowsKeysIn(text: string): string {
  return text.replace(/[⌃⌥⇧⌘]+(?:↑↓|[↑↓←→↵↩⏎⌫]|[!-~])?|[⌫↵↩⏎]/gu, (found) => {
    // "⌥-drag" is a word, not the key "-"; "⌘-" (zoom) is. Two arrows share their modifiers.
    if (found === "⌥-") return "Alt-";
    if (found.endsWith("↑↓")) return `${windowsKeys(found.slice(0, -1))}↓`;
    const last = found.slice(-1);
    if (/[)\]};:]/.test(last)) return windowsKeys(found.slice(0, -1)) + last;
    return windowsKeys(found);
  });
}

/** The same for this system. */
export const keysIn: (text: string) => string = WINDOWS ? windowsKeysIn : (text) => text;

type KeyEvent = Pick<KeyboardEvent, "key" | "code" | "ctrlKey" | "altKey" | "shiftKey" | "metaKey">;

/** ⌘ is held (Windows: Ctrl, not AltGr). */
export function cmd(e: Pick<KeyEvent, "ctrlKey" | "altKey" | "metaKey">): boolean {
  return WINDOWS ? e.ctrlKey && !e.altKey : e.metaKey;
}

/** ⌘ is held and nothing else (Windows: Ctrl). */
export function onlyCmd(e: KeyEvent): boolean {
  return cmd(e) && !e.altKey && !e.shiftKey && (WINDOWS ? !e.metaKey : !e.ctrlKey);
}

/** ⌥⌘ is held (Windows: Alt alone). */
export function altCmd(e: KeyEvent): boolean {
  return WINDOWS ? e.altKey && !e.ctrlKey && !e.shiftKey && !e.metaKey : e.metaKey && e.altKey;
}

const ARROWS: Record<string, string> = { ArrowUp: "↑", ArrowDown: "↓", ArrowLeft: "←", ArrowRight: "→" };

/** A key event as Windows writes a shortcut ("Ctrl+Shift+E"); null without Ctrl or Alt. */
export function windowsKeysOf(e: KeyEvent): string | null {
  // Ctrl+Alt is AltGr.
  if (e.metaKey || e.ctrlKey === e.altKey) return null;
  let key = e.key;
  if (/^[a-z]$/i.test(key)) key = key.toUpperCase();
  // Shift+1 gives "!", and a letter on a non-Latin layout something else: the key's place then.
  else if (/^(?:Key[A-Z]|Digit\d)$/.test(e.code)) key = e.code.slice(-1);
  else key = ARROWS[key] ?? key;
  return [e.ctrlKey && "Ctrl", e.shiftKey && "Shift", e.altKey && "Alt", key].filter(Boolean).join("+");
}
