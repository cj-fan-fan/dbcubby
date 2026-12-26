// 新手界面 (1.15.0): a short note at the bottom of the window — why a command did nothing
// (「先在左边选一张表」), or what a mode switch kept. Goes away by itself; never asks anything.
import { Info, X } from "lucide-react";
import { useEffect } from "react";

import { useUi } from "@/stores/ui";
import { tr } from "@/i18n";

/** How long a note stays. */
export const HINT_MS = 6_000;

export function HintToast() {
  const hint = useUi((s) => s.hint);
  const dismiss = useUi((s) => s.dismissHint);
  useEffect(() => {
    if (!hint) return;
    const timer = setTimeout(() => {
      if (useUi.getState().hint?.at === hint.at) dismiss();
    }, HINT_MS);
    return () => clearTimeout(timer);
  }, [hint, dismiss]);
  if (!hint) return null;
  return (
    <div className="pointer-events-none fixed inset-x-0 bottom-10 z-50 flex justify-center">
      <div
        role="status"
        data-testid="hint-toast"
        className="pointer-events-auto flex max-w-[480px] items-start gap-2 rounded-lg border border-border bg-popover px-3 py-2 text-[12.5px] leading-snug shadow-lg"
      >
        <Info className="mt-0.5 size-3.5 shrink-0 text-primary" />
        <span className="min-w-0 flex-1">{hint.text}</span>
        <button className="rounded p-0.5 text-muted-foreground hover:bg-hover hover:text-foreground" title={tr("common.close")} onClick={dismiss}>
          <X className="size-3.5" />
        </button>
      </div>
    </div>
  );
}
