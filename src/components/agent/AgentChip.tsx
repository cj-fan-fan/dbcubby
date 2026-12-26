import { Bot, Pause } from "lucide-react";
import { lazy, Suspense, useEffect, useRef, useState } from "react";

import { cn } from "@/lib/utils";
import { useAgent } from "@/stores/agent";
import { tr } from "@/i18n";

// The popover (recent calls, pause) loads the first time the chip is clicked.
const AgentPopover = lazy(() => import("./AgentPopover"));

function agoShort(at: number, now: number): string {
  const s = Math.max(0, Math.round((now - at) / 1000));
  if (s < 10) return tr("notes.justNow");
  if (s < 60) return tr("agent.sAgo", { s });
  if (s < 3600) return tr("notes.minAgo", { Math: Math.floor(s / 60) });
  return tr("notes.hAgo", { Math: Math.floor(s / 3600) });
}

/**
 * Status bar: while the AI agent service is on, how many agents are connected and when the
 * last call came (click: recent calls and 暂停所有 agent 访问). Nothing while it is off.
 */
export function AgentChip() {
  const status = useAgent((s) => s.status);
  const pending = useAgent((s) => s.approvals.length);
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  const [now, setNow] = useState(() => Date.now());
  const enabled = !!status?.enabled;
  const last = status?.lastCallAt ?? null;

  // "3 分钟前" stays right; only while there is something to show.
  useEffect(() => {
    if (!enabled || last === null) return;
    setNow(Date.now());
    const t = window.setInterval(() => setNow(Date.now()), 15_000);
    return () => window.clearInterval(t);
  }, [enabled, last]);

  if (!status || !enabled) return null;
  const clients = status.clients.length;
  const throttled = status.throttled ?? [];
  const needsSync = status.needsSync ?? [];
  const text = status.paused
    ? tr("agent.agentPaused")
    : !status.listening
      ? tr("agent.agentServiceNotRunning")
      : clients > 0
        ? tr("agent.agents", { clients, lastSeen: last ? ` · ${agoShort(last, now)}` : "" })
        : tr("agent.agentAvailable", { last: last ? tr("agent.last", { last: agoShort(last, now) }) : "" });
  return (
    <div ref={ref} className="relative flex min-w-0 items-center">
      <button
        className={cn(
          "flex min-w-0 items-center gap-1 rounded px-1 hover:bg-hover hover:text-foreground",
          open && "bg-hover text-foreground",
          (status.paused || !status.listening || throttled.length > 0 || needsSync.length > 0) && "text-warning",
          pending > 0 && "text-primary",
        )}
        onClick={() => setOpen((o) => !o)}
        title={
          throttled.length > 0
            ? tr("agent.agentMadeUnusuallyManyCalls", { throttled: throttled.join(tr("common.listSep")) })
            : needsSync.length > 0
              ? tr("agent.ownAccountsPrivilegesNeedSyncing", { needsSync: needsSync.map((n) => n.name).join(tr("common.listSep")) })
              : tr("agent.aiAgentRecentCallsPause")
        }
        // A label replaces the text for a screen reader, and this has to be heard too.
        aria-label={status.paused ? tr("agent.agentPaused") : tr("agent.aiAgentStatus")}
      >
        {status.paused ? <Pause className="size-3 shrink-0" /> : <Bot className={cn("size-3 shrink-0", clients > 0 && "text-success")} />}
        <span className="truncate">{text}</span>
        {throttled.length > 0 && !status.paused && (
          <span className="shrink-0 rounded-full bg-warning/15 px-1 text-[10px] leading-[14px] text-warning">{tr("agent.tooManyCallsSlowed")}</span>
        )}
        {needsSync.length > 0 && (
          <span className="shrink-0 rounded-full bg-warning/15 px-1 text-[10px] leading-[14px] text-warning">{tr("agent.privilegesNeedSync")}</span>
        )}
        {pending > 0 && <span className="rounded-full bg-primary px-1 text-[10px] leading-[14px] text-primary-foreground">{tr("agent.approve", { pending })}</span>}
      </button>
      {open && ref.current && (
        <Suspense fallback={null}>
          <AgentPopover anchor={ref.current} onClose={() => setOpen(false)} />
        </Suspense>
      )}
    </div>
  );
}
