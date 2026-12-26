import { useLayoutEffect, useRef } from "react";

import { cn } from "@/lib/utils";
import { tr } from "@/i18n";

/**
 * The row at the top of a tab. When it gets too narrow its contents give way in steps, so
 * the window can be small without anything breaking:
 *
 *   1. long texts get shorter (生产环境 → 生产, 第 3 / 120 页 → 3 / 120, hints disappear);
 *   2. secondary buttons keep only their icon (the tooltip still says what they do);
 *   3. so do the main ones (执行, 保存…), and the gaps get smaller;
 *   4. if even that does not fit, the row wraps onto a second line (the group on the right
 *      moves down as a whole), so nothing is ever out of sight.
 *
 * The step is measured, not guessed from a breakpoint: after every resize or content change
 * the row tries 0, 1, 2, 3 and keeps the first that fits, else 4. Text never wraps inside an
 * item (a CJK label in a squeezed flex item would otherwise stack one character per line).
 * A single item wider than the whole row (never in practice) scrolls sideways.
 *
 * Elements marked `data-tb-keep` (the table / collection / key name) count as "not fitting"
 * while they are cut off below `data-tb-keep` pixels (default 240), so labels go before names;
 * `data-tb-keep="all"` (the connection name) counts until it is whole, so everything else
 * gives way first and the row wraps rather than cutting it.
 * Give a name `NAME` (no shrinking, at most 40% of the row) so it never disappears.
 * Children style themselves with `group-data-[tb1]/tb:…` etc., or use the helpers below.
 */
export function Toolbar({
  prod,
  className,
  children,
  end,
}: {
  prod?: boolean;
  className?: string;
  children: React.ReactNode;
  /**
   * 1.17.0: pinned at the right end, outside what scrolls sideways (a table's changes, 放弃,
   * 保存): it gives way in the same steps, but never goes out of sight.
   */
  end?: React.ReactNode;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const inner = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    let frame = 0;
    const fit = () => {
      frame = 0;
      fitToolbar(el, inner.current ?? undefined);
    };
    const schedule = () => {
      if (!frame) frame = requestAnimationFrame(fit);
    };
    fitToolbar(el, inner.current ?? undefined);
    const ro = new ResizeObserver(schedule);
    ro.observe(el);
    // Texts and buttons that come and go (counts, a transaction's 提交 / 回滚, lazy parts).
    const mo = new MutationObserver(schedule);
    mo.observe(el, { subtree: true, childList: true, characterData: true });
    return () => {
      ro.disconnect();
      mo.disconnect();
      if (frame) cancelAnimationFrame(frame);
    };
  }, []);
  if (end) {
    return (
      <div
        ref={ref}
        className={cn(
          "group/tb flex h-9 shrink-0 items-center gap-2 overflow-x-auto overflow-y-hidden border-b border-border whitespace-nowrap [scrollbar-width:none]",
          "data-[tb3]:gap-1 data-[tb4]:h-auto data-[tb4]:min-h-9 data-[tb4]:py-1",
          prod && "bg-prod-soft",
          className,
        )}
      >
        <div
          ref={inner}
          className="flex min-w-0 flex-1 items-center gap-2 self-stretch overflow-x-auto overflow-y-hidden [scrollbar-width:none] group-data-[tb3]/tb:gap-1 group-data-[tb4]/tb:flex-wrap group-data-[tb4]/tb:gap-y-1"
        >
          {children}
        </div>
        <div className="flex shrink-0 items-center gap-1">{end}</div>
      </div>
    );
  }
  return (
    <div
      ref={ref}
      className={cn(
        "group/tb flex h-9 shrink-0 items-center gap-2 overflow-x-auto overflow-y-hidden border-b border-border whitespace-nowrap [scrollbar-width:none]",
        "data-[tb3]:gap-1 data-[tb4]:h-auto data-[tb4]:min-h-9 data-[tb4]:flex-wrap data-[tb4]:gap-y-1 data-[tb4]:py-1",
        prod && "bg-prod-soft",
        className,
      )}
    >
      {children}
    </div>
  );
}

/** Steps 1–3 make the contents smaller; step 4 wraps the row. */
export const TOOLBAR_STEPS = 4;

/** For the name at the start of a toolbar: whole if it fits in 40% of the row, cut off with … beyond. */
export const NAME = "max-w-[40%] shrink-0 truncate";

/**
 * Picks the first step at which `el` fits; exported for tests. `inner`: the part that scrolls
 * when the row has a pinned end (it must fit too).
 */
export function fitToolbar(el: HTMLElement, inner?: HTMLElement): number {
  // Hidden (an inactive tab): nothing to measure; it is fitted again when it shows.
  if (el.clientWidth === 0) return setStep(el, 0);
  for (let step = 0; step < TOOLBAR_STEPS; step++) {
    // Steps 0–3 on one line; the first that fits wins.
    setStep(el, step);
    if (fits(el) && (!inner || inner.scrollWidth <= inner.clientWidth + 1)) return step;
  }
  return setStep(el, TOOLBAR_STEPS);
}

function setStep(el: HTMLElement, step: number): number {
  for (let i = 1; i <= TOOLBAR_STEPS; i++) el.toggleAttribute(`data-tb${i}`, step >= i);
  return step;
}

function fits(el: HTMLElement): boolean {
  if (el.scrollWidth > el.clientWidth + 1) return false;
  for (const k of el.querySelectorAll<HTMLElement>("[data-tb-keep]")) {
    const want = k.dataset.tbKeep === "all" ? k.scrollWidth : Math.min(k.scrollWidth, Number(k.dataset.tbKeep) || 240);
    if (k.clientWidth + 1 < want) return false;
  }
  return true;
}

/** Items that belong together (undo / redo / save…) and move to the next line as one when the row wraps. */
export function TbGroup({ className, children }: { className?: string; children: React.ReactNode }) {
  return <div className={cn("flex shrink-0 items-center gap-2 group-data-[tb3]/tb:gap-1", className)}>{children}</div>;
}

const SR_ONLY = { 2: "group-data-[tb2]/tb:sr-only", 3: "group-data-[tb3]/tb:sr-only" } as const;
const HIDE = {
  1: "group-data-[tb1]/tb:hidden",
  2: "group-data-[tb2]/tb:hidden",
  3: "group-data-[tb3]/tb:hidden",
} as const;
const SHOW = {
  1: "hidden group-data-[tb1]/tb:inline",
  2: "hidden group-data-[tb2]/tb:inline",
  3: "hidden group-data-[tb3]/tb:inline",
} as const;

/**
 * A button's text that leaves only the icon from `step` on: 2 for secondary buttons, 3 for
 * the main action. Screen readers still read it; give the button a `title` for the tooltip.
 */
export function TbText({ step = 2, keep, children }: { step?: 2 | 3; keep?: boolean; children: React.ReactNode }) {
  // `keep`: the text never goes (simple mode's 编辑 / 完成编辑 / 保存); the row wraps instead.
  return <span className={keep ? undefined : SR_ONLY[step]}>{children}</span>;
}

/** Shown until `step`, then gone (hints, the less important half of a label). */
export function TbHide({ step = 1, className, children }: { step?: 1 | 2 | 3; className?: string; children: React.ReactNode }) {
  return <span className={cn(HIDE[step], className)}>{children}</span>;
}

/** `full` until `step`, then `short`. */
export function TbAlt({ step = 1, full, short }: { step?: 1 | 2 | 3; full: React.ReactNode; short: React.ReactNode }) {
  return (
    <>
      <span className={HIDE[step]}>{full}</span>
      <span className={SHOW[step]}>{short}</span>
    </>
  );
}

/**
 * The red 生产环境 mark of a production connection. In a toolbar it shortens to 生产 at step 1;
 * elsewhere (dialogs) it is always the full text.
 */
export function ProdBadge({ className }: { className?: string }) {
  return (
    <span
      title={tr("common.production")}
      className={cn(
        "shrink-0 rounded bg-prod px-1.5 py-px text-[10.5px] font-semibold whitespace-nowrap text-white",
        className,
      )}
    >
      {tr("common.prodShort")}<span className={HIDE[1]}>{tr("common.prodRest")}</span>
    </span>
  );
}
