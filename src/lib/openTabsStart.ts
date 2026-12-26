// 1.17.0: at start (once the connections are listed, after the window shows) the tabs of the
// last run come back, dormant; from then on the tabs are kept as they change.
import { keepTabs, loadOpenTabs } from "@/lib/openTabs";
import { savedTabs, useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import { joinSentences, tr } from "@/i18n";
import { traceMark } from "@/lib/trace";

let keeper: ReturnType<typeof keepTabs> | null = null;

export async function startOpenTabs(): Promise<void> {
  if (keeper) return;
  try {
    const loaded = await loadOpenTabs();
    const { missing } = useTabs.getState().restoreTabs(loaded.tabs ?? [], loaded.active ?? null, !!loaded.crashed);
    traceMark(`tabs restored: ${loaded.tabs?.length ?? 0}`);
    const said = [
      missing > 0 && tr("tabs.restoreMissing", { n: missing }),
      loaded.renamed && tr("tabs.restoreRenamed", { name: loaded.renamed }),
      loaded.dropped > 0 && tr("tabs.restoreDropped"),
    ].filter((s): s is string => !!s);
    if (said.length > 0) useUi.getState().showHint(joinSentences(said));
  } catch {
    // Nothing comes back; the app starts as before.
  }
  keeper = keepTabs(savedTabs, (fn) => useTabs.subscribe((s, prev) => (s.tabs !== prev.tabs || s.activeId !== prev.activeId) && fn()));
}

/** The tabs as they are, kept before quitting (after the transactions were resolved). */
export async function flushOpenTabs(): Promise<void> {
  await keeper?.flush(true);
}
