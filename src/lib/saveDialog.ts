// The save panel. Windows refuses some names (`a:b.csv`, `con.sql`, `a.`): a suggested name
// with such a thing in it would make its dialog fail, so they are replaced first.
import { save, type SaveDialogOptions } from "@tauri-apps/plugin-dialog";

import { WINDOWS } from "@/lib/platform";

/** The same rule as `platform::names::for_windows` in src-tauri. */
export function windowsFileName(name: string): string {
  // eslint-disable-next-line no-control-regex
  let out = name.replace(/["*:<>?|\\/\u0000-\u001f\u007f-\u009f]/g, "_").replace(/[. ]+$/, (m) => "_".repeat(m.length));
  if (/^(?:con|prn|aux|nul|conin\$|conout\$|(?:com|lpt)[1-9\u00b9\u00b2\u00b3]) *(?:\.|$)/i.test(out)) out = `_${out}`;
  return out || "_";
}

export function saveDialog(options: SaveDialogOptions): Promise<string | null> {
  const name = options.defaultPath;
  return save(WINDOWS && name ? { ...options, defaultPath: windowsFileName(name) } : options);
}
