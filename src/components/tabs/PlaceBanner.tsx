// The line above a tab whose connection was changed to lead elsewhere: where the content below
// was read and where the connection leads now. Tables, documents, keys, designs and diagrams
// have 刷新 (nothing can be changed before); an editor's old results are only marked.
import { RefreshCw, TriangleAlert } from "lucide-react";

import { Button } from "@/components/ui/button";
import { joinSentences, tr } from "@/i18n";
import { type Place, placeLabel } from "@/lib/place";
import { useConnections } from "@/stores/connections";
import { resultMoved, type Tab, tabMoved, unsavedCount, useTabs } from "@/stores/tabs";

/** The place of the first result still shown that was read elsewhere. */
export function oldResult(t: Tab, now: Place | undefined): Place | null | undefined {
  if (!now) return undefined;
  switch (t.kind) {
    case "query": {
      const r = [...t.results.filter((x) => x.isQuery), ...(t.pinned ?? []).map((p) => p.result)].find((x) => resultMoved(t, x.place, now));
      return r && (r.place ?? null);
    }
    case "mongo": {
      const r = t.results.find((x) => x.result.kind !== "message" && resultMoved(t, x.result.place, now));
      return r && (r.result.place ?? null);
    }
    case "redisConsole":
      return t.shown?.find((p) => p.key !== now.key);
    default:
      return undefined;
  }
}

export function PlaceBanner({ tab }: { tab: Tab }) {
  const now = useConnections((s) => (tab.connId ? s.places[tab.connId] : undefined));
  if (!now) return null;
  const content = tabMoved(tab, now);
  const old = content ? (tab.from ?? null) : oldResult(tab, now);
  if (old === undefined) return null;
  const own = (tab.kind !== "query" && tab.kind !== "mongo") || tab.database !== null;
  const names = { to: placeLabel(now, old, own), from: old?.label ? placeLabel(old, now, own) : tr("tabs.elsewhere") };
  const text = content ? tr("tabs.movedContent", names) : tr(tab.kind === "redisConsole" ? "tabs.movedReplies" : "tabs.movedResults", names);
  const unsaved = content && !(tab.kind === "design" && tab.isNew) ? unsavedCount(tab) + (tab.kind === "redisKey" && tab.draft ? 1 : 0) : 0;
  const line = joinSentences(unsaved > 0 ? [text, tr("tabs.movedUnsaved", { n: unsaved })] : [text]);
  return (
    <div role="status" className="flex shrink-0 items-center gap-2 border-b border-border bg-warning/10 px-3 py-1 text-[12.5px] text-warning">
      <TriangleAlert className="size-3.5 shrink-0" />
      <div className="selectable line-clamp-2 min-w-0 flex-1 break-words" title={line}>
        {line}
      </div>
      {content && (
        <Button size="sm" variant="secondary" className="shrink-0" onClick={() => void useTabs.getState().readFromNow(tab.id)}>
          <RefreshCw />
          {tr("sidebar.refresh")}
        </Button>
      )}
    </div>
  );
}
