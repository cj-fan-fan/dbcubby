// Windows' wording (1.16 step A). The dictionaries in ../zh and ../en are written for macOS;
// here are the texts that name something Windows calls differently (Finder, the keychain, the
// Dock). Shortcuts need no entry: `forWindows` rewrites them in every text.
// Loaded only on Windows, with the language's dictionary.
import type { Key, Lang } from "../index";
import { windowsKeysIn } from "@/lib/keys";

export type WinTexts = Partial<Record<Key, string>>;

export async function winTexts(lang: Lang): Promise<WinTexts> {
  return (await (lang === "zh" ? import("./zh") : import("./en"))).default;
}

/** The dictionary `d` as Windows shows it. */
export function forWindows(d: Record<string, Record<string, string>>, win: WinTexts): Record<string, Record<string, string>> {
  return Object.fromEntries(
    Object.entries(d).map(([ns, texts]) => [
      ns,
      Object.fromEntries(Object.entries(texts).map(([k, v]) => [k, windowsKeysIn(win[`${ns}.${k}` as Key] ?? v)])),
    ]),
  );
}
