// "The sentinels moved the master": shown after a Redis failover (the connection has already
// switched to the new master by itself). Top right, so it does not cover the transfer panel.
import { ArrowRight, RefreshCw, X } from "lucide-react";
import { useEffect } from "react";

import { useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import { tr } from "@/i18n";

/** Notices go away by themselves after this long. */
const SHOWN_MS = 30_000;

export default function FailoverNotices() {
  const failovers = useUi((s) => s.failovers);
  const dismiss = useUi((s) => s.dismissFailover);
  useEffect(() => {
    if (failovers.length === 0) return;
    const oldest = Math.min(...failovers.map((f) => f.at));
    const timer = setTimeout(() => dismiss(oldest), Math.max(0, oldest + SHOWN_MS - Date.now()));
    return () => clearTimeout(timer);
  }, [failovers, dismiss]);

  return (
    <div className="pointer-events-none fixed top-12 right-3 z-40 flex w-[340px] flex-col gap-2">
      {failovers.map((f) => {
        const name = useConnections.getState().getConfig(f.connId)?.name ?? f.masterName;
        return (
          <div
            key={f.at}
            role="status"
            className="pointer-events-auto flex flex-col gap-1.5 rounded-lg border border-border bg-popover px-3 py-2.5 text-[12.5px] shadow-lg"
          >
            <div className="flex items-center gap-1.5">
              <RefreshCw className="size-3.5 shrink-0 text-warning" />
              <span className="min-w-0 flex-1 truncate font-medium">{tr("redis.primarySwitched", { name })}</span>
              <button
                className="rounded p-0.5 text-muted-foreground hover:bg-hover hover:text-foreground"
                title={tr("common.close")}
                onClick={() => dismiss(f.at)}
              >
                <X className="size-3.5" />
              </button>
            </div>
            <div className="flex items-center gap-1.5 font-mono text-[11.5px] text-muted-foreground">
              <span className="truncate">{f.from}</span>
              <ArrowRight className="size-3 shrink-0" />
              <span className="truncate text-foreground">{f.to}</span>
            </div>
            <span className="text-xs leading-snug text-muted-foreground">
              {tr("redis.sentinelPerformedFailoverAppConnecte", { masterName: f.masterName })}</span>
            <button
              className="w-fit text-xs text-primary hover:underline"
              onClick={() => {
                useTabs.getState().openStatus(f.connId);
                dismiss(f.at);
              }}
            >
              {tr("redis.viewNodes")}</button>
          </div>
        );
      })}
    </div>
  );
}
