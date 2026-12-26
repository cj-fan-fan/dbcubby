import { AlertCircle, Loader2, Square, Timer, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

import { scheduleApi } from "@/lib/schedule";
import { cn, formatBytes, formatCount, formatDuration } from "@/lib/utils";
import { useSchedule } from "@/stores/schedule";
import { useTabs } from "@/stores/tabs";
import { tr } from "@/i18n";

/**
 * Status bar: a quiet chip while scheduled tasks run (click: progress and 停止), or after one
 * failed (click: open it in the panel). Nothing when idle.
 */
export function ScheduleChip() {
  const running = useSchedule((s) => s.running);
  const failure = useSchedule((s) => s.failure);
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => {
    if (!open) return;
    setNow(Date.now());
    const t = window.setInterval(() => setNow(Date.now()), 1000);
    const away = (e: MouseEvent) => {
      const n = e.target as Node;
      // A press on <html> itself (WebKit sends one at -1,-1 when an inactive window is clicked)
      // is not a click elsewhere: closing then would swallow the click on 停止.
      if (n === document.documentElement) return;
      if (!ref.current?.contains(n) && !popRef.current?.contains(n))
        setOpen(false);
    };
    window.addEventListener("mousedown", away);
    return () => {
      window.clearInterval(t);
      window.removeEventListener("mousedown", away);
    };
  }, [open]);
  useEffect(() => {
    if (running.length === 0) setOpen(false);
  }, [running.length]);

  if (running.length === 0 && !failure) return null;
  const openPanel = (taskId?: string) => {
    setOpen(false);
    useTabs.getState().openSchedules(taskId ?? null);
  };

  if (running.length === 0 && failure) {
    return (
      <span className="flex min-w-0 items-center gap-1 text-destructive">
        <button
          className="flex min-w-0 items-center gap-1 hover:underline"
          title={failure.message}
          onClick={() => {
            openPanel(failure.taskId);
            useSchedule.getState().dismissFailure();
          }}
        >
          <AlertCircle className="size-3 shrink-0" />
          <span className="truncate">{tr("schedule.scheduledTaskFailed", { name: failure.name })}</span>
        </button>
        <button
          className="rounded p-px hover:bg-hover"
          title={tr("tabs.got")}
          onClick={() => useSchedule.getState().dismissFailure()}
        >
          <X className="size-3" />
        </button>
      </span>
    );
  }

  const first = running[0];
  const p = first.progress;
  const detail = [p.stage, p.rows > 0 ? tr("schedule.rows", { rows: formatCount(p.rows) }) : ""]
    .filter(Boolean)
    .join(" · ");
  return (
    <div ref={ref} className="relative flex min-w-0 items-center">
      <button
        className={cn(
          "flex min-w-0 items-center gap-1 rounded px-1 hover:bg-hover hover:text-foreground",
          open && "bg-hover text-foreground",
        )}
        onClick={() => setOpen((o) => !o)}
        title={tr("schedule.runningScheduledTasks")}
      >
        <Loader2 className="size-3 shrink-0 animate-spin" />
        <span className="truncate">
          {tr("schedule.scheduledTask", { name: first.name, more: running.length > 1 ? tr("schedule.more", { runningCount: running.length }) : "", detail: detail ? ` · ${detail}` : "" })}
        </span>
      </button>
      {open &&
        ref.current &&
        // Fixed, in <body>: inside the status bar the panels above won the clicks (WebKit),
        // although the popover was drawn on top.
        createPortal(
          <div
            ref={popRef}
            className="fixed z-[60] w-80 rounded-lg border border-border bg-popover p-1.5 text-[12px] text-foreground shadow-lg"
            style={{
              right: Math.max(
                8,
                window.innerWidth - ref.current.getBoundingClientRect().right,
              ),
              bottom:
                window.innerHeight -
                ref.current.getBoundingClientRect().top +
                4,
            }}
          >
            {running.map((r) => (
              <div
                key={r.taskId}
                className="flex items-start gap-2 rounded-md px-2 py-1.5 hover:bg-hover"
              >
                <Timer className="mt-0.5 size-3.5 shrink-0 text-muted-foreground" />
                <button
                  className="min-w-0 flex-1 text-left"
                  onClick={() => openPanel(r.taskId)}
                >
                  <div className="truncate font-medium">{r.name}</div>
                  <div className="truncate text-[11px] text-muted-foreground">
                    {[
                      r.progress.stage || tr("schedule.started"),
                      r.progress.itemsTotal > 1
                        ? `${r.progress.itemsDone + 1}/${r.progress.itemsTotal}`
                        : "",
                      r.progress.rows > 0
                        ? tr("schedule.rows", { rows: formatCount(r.progress.rows) })
                        : "",
                      r.progress.bytes > 0 ? formatBytes(r.progress.bytes) : "",
                      formatDuration(now - r.startedAt),
                    ]
                      .filter(Boolean)
                      .join(" · ")}
                  </div>
                </button>
                <button
                  className="flex shrink-0 items-center gap-1 rounded px-1.5 py-0.5 text-[11px] text-destructive hover:bg-destructive/10"
                  aria-label={tr("schedule.stop", { name: r.name })}
                  onClick={() => void scheduleApi.cancel(r.taskId)}
                >
                  <Square className="size-2.5 fill-current" />
                  {tr("tabs.stop")}</button>
              </div>
            ))}
            <button
              className="mt-0.5 w-full rounded-md px-2 py-1 text-left text-[11.5px] text-muted-foreground hover:bg-hover"
              onClick={() => openPanel()}
            >
              {tr("schedule.openScheduledTasks")}</button>
          </div>,
          document.body,
        )}
    </div>
  );
}
