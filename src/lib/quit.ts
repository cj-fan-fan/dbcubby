// What is asked before the app ends, whether it quits or a new version is put in its place
// (1.18.0): unsaved changes, open transactions, imports, exports and scheduled tasks that run.
// Afterwards the open tabs are written down as they are, for the next start.
import { flushOpenTabs } from "@/lib/openTabsStart";
import { useTabs } from "@/stores/tabs";
import { stopSchedulesBeforeQuit } from "@/stores/schedule";
import { stopTransfersBeforeQuit } from "@/stores/transfers";

let asking = false;

/**
 * Asks, then runs `then`. `false`: the user stays (or is being asked already), and nothing was
 * done that quitting would need. `action` completes "… before {action}?".
 */
export async function afterQuitQuestions(action: string, then: () => Promise<unknown>): Promise<boolean> {
  if (asking) return false;
  asking = true;
  try {
    const tabs = useTabs.getState();
    if (!(await tabs.resolveUnsaved(() => true, action))) return false;
    await tabs.refreshTx();
    if (!(await tabs.resolveOpenTx(() => true, action))) return false;
    if (!(await stopTransfersBeforeQuit()) || !(await stopSchedulesBeforeQuit())) return false;
    await flushOpenTabs();
    await then();
    return true;
  } finally {
    asking = false;
  }
}
