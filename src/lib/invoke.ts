// Every command of the app goes through this `invoke` (not `@tauri-apps/api/core`'s directly,
// see invoke.test.ts): a failure is noted for 报告问题 (`src/lib/report.ts`, memory only), then
// thrown on as it was. Tauri's own `window.__TAURI_INTERNALS__.invoke` can't be wrapped: it is
// defined read-only.
import { invoke as tauriInvoke, type InvokeArgs, type InvokeOptions } from "@tauri-apps/api/core";

import { noteFailure } from "./report";

export function invoke<T>(...call: [cmd: string, args?: InvokeArgs, options?: InvokeOptions]): Promise<T> {
  const fail = (e: unknown) => {
    try {
      noteFailure(call[0], call[1], e);
    } catch {
      // Noting must never change what the caller sees.
    }
    throw e;
  };
  let p: Promise<T>;
  try {
    p = Promise.resolve(tauriInvoke<T>(...call));
  } catch (e) {
    return fail(e);
  }
  return p.catch(fail);
}
