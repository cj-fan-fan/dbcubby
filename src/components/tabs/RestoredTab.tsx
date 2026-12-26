// 1.17.0: a tab brought back from the last run. Until it is clicked it reads nothing and
// connects nowhere (`DormantView`); what didn't come back is said above it (`RestoredBanner`).
import { History, Info, KeyRound, X } from "lucide-react";

import { Button } from "@/components/ui/button";
import { dbName } from "@/lib/redis";
import { nodeKey, useConnections } from "@/stores/connections";
import { type Tab, useTabs } from "@/stores/tabs";
import { tr } from "@/i18n";

export function DormantView({ tab }: { tab: Tab }) {
  const { wakeTab, closeTab } = useTabs.getState();
  if (tab.kind === "redisKey" && tab.keyNotKept) {
    const db = dbName(tab.db);
    const show = async () => {
      const c = useConnections.getState();
      await c.expandConnection(tab.connId);
      await c.expandDatabase(tab.connId, db);
      c.setSelected(nodeKey.db(tab.connId, db));
      void closeTab(tab.id, { force: true });
    };
    return (
      <div className="flex h-full flex-col items-center justify-center gap-3 px-8 text-center">
        <KeyRound className="size-8 text-muted-foreground/60" />
        <div className="max-w-[440px] text-[12.5px] leading-relaxed text-muted-foreground">{tr("tabs.dormantKey", { db })}</div>
        <Button size="sm" onClick={() => void show()}>
          {tr("tabs.dormantKeyOpen", { db })}
        </Button>
      </div>
    );
  }
  return (
    <div className="flex h-full flex-col items-center justify-center gap-3 px-8 text-center">
      <History className="size-8 text-muted-foreground/60" />
      <div className="text-[14px] font-medium">{tr("tabs.dormantTitle")}</div>
      <div className="max-w-[440px] text-[12.5px] leading-relaxed text-muted-foreground">{tr("tabs.dormantText")}</div>
      <Button size="sm" onClick={() => wakeTab(tab.id)}>
        {tr("tabs.dormantOpen")}
      </Button>
    </div>
  );
}

/** What didn't come back with the tab: its text (a password, too long), its transaction. */
export function RestoredBanner({ tab }: { tab: Tab }) {
  const r = tab.restored;
  if (!r) return null;
  const lines = [
    r.txLost && tr("tabs.restoredTxLost"),
    r.notSaved === "password" && tr("tabs.restoredPassword"),
    r.notSaved === "tooLong" && tr("tabs.restoredTooLong"),
    r.notSaved === "overTotal" && tr("tabs.restoredOverTotal"),
  ].filter((l): l is string => !!l);
  if (lines.length === 0) return null;
  return (
    <div className="flex shrink-0 items-start gap-2 border-b border-border bg-warning/10 px-3 py-1.5 text-[12px]">
      <Info className="mt-0.5 size-3.5 shrink-0 text-warning" />
      <div className="min-w-0 flex-1">
        {lines.map((l) => (
          <div key={l}>{l}</div>
        ))}
      </div>
      <button className="rounded p-0.5 text-muted-foreground hover:bg-hover" aria-label={tr("common.close")} onClick={() => useTabs.getState().dismissRestored(tab.id)}>
        <X className="size-3.5" />
      </button>
    </div>
  );
}
