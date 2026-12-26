import { CircleSlash, ListChecks, Pause, Play, Settings2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

import { type Activity, agentApi } from "@/lib/agent";
import { ago, outcomeLabel, syncReason, toolLabel } from "@/lib/agentText";
import { shownKept } from "@/lib/notKept";
import { cn } from "@/lib/utils";
import { keys } from "@/lib/keys";
import { useAgent } from "@/stores/agent";
import { useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import { tr, trx } from "@/i18n";

/** The status bar chip's popover: connected agents, the last calls, pause / resume. */
export default function AgentPopover({ anchor, onClose }: { anchor: HTMLElement; onClose: () => void }) {
  const status = useAgent((s) => s.status);
  const version = useAgent((s) => s.version);
  const [recent, setRecent] = useState<Activity[] | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const now = Date.now();

  useEffect(() => {
    void agentApi.activity({ limit: 8 }).then(setRecent, () => setRecent([]));
  }, [version]);

  useEffect(() => {
    const away = (e: MouseEvent) => {
      const n = e.target as Node;
      // WebKit sends a press on <html> when an inactive window is clicked: not a click elsewhere.
      if (n === document.documentElement) return;
      if (!anchor.contains(n) && !popRef.current?.contains(n)) onClose();
    };
    const esc = (e: KeyboardEvent) => e.key === "Escape" && onClose();
    window.addEventListener("mousedown", away);
    window.addEventListener("keydown", esc);
    return () => {
      window.removeEventListener("mousedown", away);
      window.removeEventListener("keydown", esc);
    };
  }, [anchor, onClose]);

  if (!status) return null;
  const pause = async (paused: boolean) => {
    setBusy(true);
    try {
      useAgent.getState().setStatus(await agentApi.pause(paused));
      setError(null);
    } catch (e) {
      setError((e as { message?: string }).message ?? String(e));
    } finally {
      setBusy(false);
    }
  };
  const rect = anchor.getBoundingClientRect();
  return createPortal(
    <div
      ref={popRef}
      role="dialog"
      data-switch-ok
      aria-label={tr("agent.aiAgentTab")}
      className="fixed z-[60] w-96 rounded-lg border border-border bg-popover p-1.5 text-[12px] text-foreground shadow-lg"
      style={{ right: Math.max(8, window.innerWidth - rect.right), bottom: window.innerHeight - rect.top + 4 }}
    >
      <div className="px-2 pt-1 pb-1.5">
        <div className="font-medium">
          {status.paused ? tr("agent.allAgentAccessPaused") : tr("agent.agentsConnectedConnectionsOpen", { clientsCount: status.clients.length, openConnections: status.openConnections })}
        </div>
        {status.clients.length > 0 && (
          <div className="mt-0.5 truncate text-[11px] text-muted-foreground">
            {status.clients.map((c) => `${c.name}${c.calls ? tr("agent.callsInParens", { calls: c.calls }) : ""}`).join(tr("common.listSep"))}
          </div>
        )}
        {status.error && <div className="mt-0.5 text-[11px] text-destructive">{status.error}</div>}
        {status.pauseNote && <div className="mt-0.5 text-[11px] text-warning">{status.pauseNote}</div>}
        {(status.needsSync ?? []).map((n) => (
          <div key={n.connId} className="mt-1 flex items-center gap-1.5 rounded-md bg-warning/10 px-2 py-1 text-[11px] text-warning">
            <span className="min-w-0 flex-1">
              {syncReason(n, n.name)}</span>
            <button
              type="button"
              className="shrink-0 rounded px-1 text-primary hover:underline"
              onClick={() => {
                onClose();
                useUi.getState().openEditConnection(n.connId, "agent");
              }}
            >
              {tr("agent.syncMenu")}</button>
          </div>
        ))}
      </div>
      <div className="max-h-64 overflow-auto border-y border-border/70 py-1">
        {recent === null ? (
          <div className="px-2 py-1.5 text-muted-foreground">{tr("agent.loading")}</div>
        ) : recent.length === 0 ? (
          <div className="px-2 py-1.5 text-muted-foreground">{tr("agent.noCalls")}</div>
        ) : (
          recent.map((a) => (
            <div key={a.id} className="flex items-baseline gap-2 rounded-md px-2 py-1 hover:bg-hover" title={shownKept(a.statement ?? a.message ?? "")}>
              <span className="w-14 shrink-0 text-[11px] text-muted-foreground tabular-nums">{ago(a.at, now)}</span>
              <span className="min-w-0 flex-1 truncate">
                <span className="font-medium">{toolLabel(a.tool)}</span>
                {a.connName && <span className="text-muted-foreground"> · {a.connName}</span>}
                {a.statement && <span className="font-mono text-[11px] text-muted-foreground"> {shownKept(a.statement)}</span>}
              </span>
              <span
                className={cn(
                  "shrink-0 text-[11px]",
                  a.outcome === "ok" ? "text-muted-foreground" : a.outcome === "denied" ? "text-warning" : "text-destructive",
                )}
              >
                {outcomeLabel(a.outcome)}
              </span>
            </div>
          ))
        )}
      </div>
      {error && <div className="px-2 pt-1 text-[11px] text-destructive">{error}</div>}
      <div className="flex flex-col pt-1">
        {status.paused ? (
          <button className="flex items-center gap-2 rounded-md px-2 py-1 text-left hover:bg-hover" disabled={busy} onClick={() => void pause(false)}>
            <Play className="size-3.5 text-success" />
            {tr("agent.resumeAgentAccess")}</button>
        ) : (
          <button className="flex items-center gap-2 rounded-md px-2 py-1 text-left text-destructive hover:bg-destructive/10" disabled={busy} onClick={() => void pause(true)}>
            <Pause className="size-3.5" />
            {tr("agent.pauseAllAgentAccess")}<span className="ml-auto text-[11px] text-muted-foreground">{tr("agent.cancelsRunningQueriesWritesWaiting")}</span>
          </button>
        )}
        <button
          className="flex items-center gap-2 rounded-md px-2 py-1 text-left hover:bg-hover"
          onClick={() => {
            onClose();
            useTabs.getState().openAgentActivity();
          }}
        >
          <ListChecks className="size-3.5 text-muted-foreground" />
          {trx("agent.openAgentActivity", { shortcut: <span className="ml-auto text-[11px] text-muted-foreground">{keys("⌥⌘K")}</span> })}
        </button>
        <button
          className="flex items-center gap-2 rounded-md px-2 py-1 text-left hover:bg-hover"
          onClick={() => {
            onClose();
            useUi.getState().openSettings("agent");
          }}
        >
          <Settings2 className="size-3.5 text-muted-foreground" />
          {tr("agent.aiAgentSettings")}</button>
        {status.paused && (
          <div className="flex items-center gap-1.5 px-2 pt-1 text-[11px] text-muted-foreground">
            <CircleSlash className="size-3" />
            {tr("agent.whilePausedEveryAgentCall")}</div>
        )}
      </div>
    </div>,
    document.body,
  );
}
