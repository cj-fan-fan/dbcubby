// Windows' wording: nothing shown there names a thing of macOS, no override is left over, and
// nothing on macOS says a word of Windows.
import { describe, expect, it } from "vitest";

import { windowsKeysIn } from "@/lib/keys";
import en from "../en";
import zh from "../zh";
import { forWindows, winTexts } from "./index";

type Dict = Record<string, Record<string, string>>;

const MAC = /\bMacs?\b|macOS|Finder|访达|钥匙串|[Kk]eychain|\bDock\b|程序坞|废纸篓|\bTrash\b|系统设置|System Settings|Notification Center|菜单栏|menu bar|\/Applications|\.app\b|~\/|launch(?:d|ctl)|时间机器|Time Machine|\bReturn\b|专注模式|[⌃⌥⇧⌘⌫⏎]/;
const WINDOWS = /Windows 设置|Windows Settings|资源管理器|File Explorer|凭据管理器|Credential Manager|通知区域|notification area|USERPROFILE|Ctrl\+|this PC/;
/** Names macOS for good reason. */
const ALLOWED: Record<string, string> = { "transfer.lfMacOSLinux": "line endings, by the systems that use them" };

const placeholders = (s: string) => [...s.matchAll(/\{(\w+)[},]/g)].map((m) => m[1]).sort();

describe.each([["zh", zh], ["en", en]] as const)("%s", (lang, dict) => {
  it("names nothing of macOS on Windows", async () => {
    const shown = forWindows(dict as unknown as Dict, await winTexts(lang));
    const bad: string[] = [];
    for (const [ns, texts] of Object.entries(shown)) {
      for (const [k, v] of Object.entries(texts)) if (MAC.test(v) && !(`${ns}.${k}` in ALLOWED)) bad.push(`${ns}.${k}: ${v}`);
    }
    expect(bad, "each needs an entry in src/i18n/win").toEqual([]);
  });

  it("has only overrides that replace something and keep its placeholders", async () => {
    const win = await winTexts(lang);
    for (const [key, text] of Object.entries(win)) {
      const [ns, k] = key.split(".");
      const mac = (dict as unknown as Dict)[ns]?.[k];
      expect(mac, `${key} replaces no text`).toBeDefined();
      expect(text, `${key}: the same text`).not.toBe(mac);
      expect(text, `${key}: the keys are rewritten anyway`).not.toBe(windowsKeysIn(mac));
      expect(placeholders(text), key).toEqual(placeholders(mac));
      if (lang === "en") expect(text, key).not.toMatch(/[一-鿿]/);
      else expect(text, key).not.toMatch(/[。！？] +\S/);
    }
  });

  it("says nothing of Windows on macOS", () => {
    const bad: string[] = [];
    for (const [ns, texts] of Object.entries(dict as unknown as Dict)) {
      if (ns === "win") continue; // only shown on Windows
      for (const [k, v] of Object.entries(texts)) if (WINDOWS.test(v)) bad.push(`${ns}.${k}: ${v}`);
    }
    expect(bad).toEqual([]);
  });
});
