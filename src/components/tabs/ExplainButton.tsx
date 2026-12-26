// "执行计划" in the query tabs' toolbars: estimate on click, the menu runs and measures (ANALYZE /
// executionStats) and sets its time limit. The plan views themselves load on demand.
import { Check, ChevronDown, ListTree } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { Button } from "@/components/ui/button";
import { TbText } from "@/components/ui/toolbar";
import { SHORTCUT_LABELS } from "@/lib/commands";
import type { ExplainMode } from "@/lib/explain";
import { cn } from "@/lib/utils";
import { tr } from "@/i18n";

const TIMEOUT_KEY = "explain.timeoutMs";
const MENU_WIDTH = 256;
const DEFAULT_TIMEOUT = 60_000;
export const EXPLAIN_TIMEOUTS = [
  { ms: 10_000, get label() { return tr("tabs.n10S"); } },
  { ms: 30_000, get label() { return tr("tabs.n30S"); } },
  { ms: 60_000, get label() { return tr("tabs.n1Min"); } },
  { ms: 300_000, get label() { return tr("tabs.n5Min"); } },
  { ms: 0, get label() { return tr("tabs.noLimit"); } },
];

/** Time limit of a measured run, ms; `null` = none. */
export function explainTimeoutMs(): number | null {
  let ms = DEFAULT_TIMEOUT;
  try {
    const v = localStorage.getItem(TIMEOUT_KEY);
    if (v !== null && EXPLAIN_TIMEOUTS.some((t) => String(t.ms) === v)) ms = Number(v);
  } catch {
    // Storage unavailable: the default.
  }
  return ms > 0 ? ms : null;
}

function setExplainTimeout(ms: number) {
  try {
    localStorage.setItem(TIMEOUT_KEY, String(ms));
  } catch {
    // Not remembered; the run still uses the default.
  }
}

export function ExplainButton({
  disabled,
  onExplain,
  analyzeLabel = tr("tabs.analyze"),
}: {
  disabled: boolean;
  onExplain: (mode: ExplainMode) => void;
  /** MongoDB: executionStats. */
  analyzeLabel?: string;
}) {
  // Where the menu opens (viewport coordinates): it is `fixed`, so a toolbar that scrolls
  // sideways when the window is narrow does not cut it off.
  const [open, setOpen] = useState<{ top: number; left: number } | null>(null);
  const [timeout, setTimeoutMs] = useState(() => explainTimeoutMs() ?? 0);
  const ref = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;
    const down = (e: MouseEvent) => {
      if (!ref.current?.contains(e.target as Node)) setOpen(null);
    };
    const key = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(null);
    };
    const close = () => setOpen(null);
    window.addEventListener("mousedown", down, true);
    window.addEventListener("keydown", key, true);
    window.addEventListener("resize", close);
    window.addEventListener("scroll", close, true);
    return () => {
      window.removeEventListener("mousedown", down, true);
      window.removeEventListener("keydown", key, true);
      window.removeEventListener("resize", close);
      window.removeEventListener("scroll", close, true);
    };
  }, [open]);

  const toggle = () => {
    if (open) return setOpen(null);
    const r = ref.current!.getBoundingClientRect();
    setOpen({ top: r.bottom + 4, left: Math.max(8, Math.min(r.left, window.innerWidth - MENU_WIDTH - 8)) });
  };

  const pick = (mode: ExplainMode) => {
    setOpen(null);
    onExplain(mode);
  };

  return (
    <div ref={ref} className="relative flex items-center">
      <Button
        size="sm"
        variant="ghost"
        onClick={() => onExplain("estimate")}
        disabled={disabled}
        title={tr("tabs.queryPlanStatementCursorEstimate", { explain: SHORTCUT_LABELS.explain })}
        className="rounded-r-none pr-1.5"
      >
        <ListTree />
        <TbText>{tr("tabs.explain")}</TbText>
      </Button>
      <Button
        size="sm"
        variant="ghost"
        onClick={toggle}
        disabled={disabled}
        aria-label={tr("tabs.explainOptions")}
        aria-expanded={!!open}
        title={tr("tabs.measuringTimeLimit", { analyzeLabel })}
        className={cn("rounded-l-none px-1", open && "bg-active")}
      >
        <ChevronDown className="size-3" />
      </Button>
      {open && (
        <div
          role="menu"
          style={{ top: open.top, left: open.left, width: MENU_WIDTH }}
          className="fixed z-50 rounded-md border border-border bg-popover p-1 whitespace-normal text-popover-foreground shadow-popover"
        >
          <MenuItem
            label={tr("tabs.estimatedPlan")}
            hint={tr("tabs.databaseOnlyEstimatesStatementDoesnt")}
            shortcut={SHORTCUT_LABELS.explain}
            onClick={() => pick("estimate")}
          />
          <MenuItem
            label={tr("tabs.measure", { analyzeLabel })}
            hint={tr("tabs.actuallyRunsOnceRealRow")}
            shortcut={SHORTCUT_LABELS.explain_analyze}
            onClick={() => pick("analyze")}
          />
          <div className="mx-1 my-1 h-px bg-border" />
          <div className="px-2 pt-0.5 pb-1 text-[10.5px] text-faint-foreground">{tr("tabs.timeLimitStopsAutomatically", { analyzeLabel })}</div>
          <div className="flex flex-wrap gap-1 px-1.5 pb-1">
            {EXPLAIN_TIMEOUTS.map((t) => (
              <button
                key={t.ms}
                role="menuitemradio"
                aria-checked={timeout === t.ms}
                onClick={() => {
                  setExplainTimeout(t.ms);
                  setTimeoutMs(t.ms);
                }}
                className={cn(
                  "flex h-5 items-center gap-0.5 rounded-[4px] border border-border px-1.5 text-[11px]",
                  timeout === t.ms ? "border-primary/50 bg-selection text-foreground" : "text-muted-foreground hover:bg-hover",
                )}
              >
                {timeout === t.ms && <Check className="size-3" />}
                {t.label}
              </button>
            ))}
          </div>
        </div>
      )}
    </div>
  );
}

function MenuItem({ label, hint, shortcut, onClick }: { label: string; hint: string; shortcut?: string; onClick: () => void }) {
  return (
    <button role="menuitem" onClick={onClick} className="flex w-full flex-col rounded-[5px] px-2 py-1 text-left hover:bg-hover">
      <span className="flex w-full items-center text-[12.5px]">
        {label}
        {shortcut && <span className="ml-auto text-[11px] text-faint-foreground">{shortcut}</span>}
      </span>
      <span className="text-[10.5px] text-muted-foreground">{hint}</span>
    </button>
  );
}
