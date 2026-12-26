// 术语 (1.15.0): a database word with a dotted underline. Hover shows one sentence; a click (or
// Enter) opens a card with an everyday example and what the thing is called in the user's
// project. The texts are static files loaded the first time a term is pointed at; with the
// switch off (Settings › General) the word is plain text.
import { type ReactNode, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

import { type GlossaryEntry, type TermId, useGlossary } from "@/i18n/glossary";
import { tr } from "@/i18n";
import { cn } from "@/lib/utils";
import { glossaryOn, useNovice } from "@/stores/novice";

const HOVER_MS = 400;

export function Term({ id, children, className }: { id: TermId; children: ReactNode; className?: string }) {
  const on = useNovice(glossaryOn);
  const [state, setState] = useState<"closed" | "hover" | "card">("closed");
  const [wanted, setWanted] = useState(false);
  const ref = useRef<HTMLSpanElement>(null);
  const timer = useRef<number | undefined>(undefined);
  const g = useGlossary(on && wanted);

  useEffect(() => () => window.clearTimeout(timer.current), []);
  useEffect(() => {
    if (state !== "card") return;
    const close = (e: MouseEvent | KeyboardEvent) => {
      if (e instanceof KeyboardEvent) {
        if (e.key === "Escape") setState("closed");
        return;
      }
      const t = e.target as Node | null;
      if (t && (ref.current?.contains(t) || document.getElementById(`term-card-${id}`)?.contains(t))) return;
      setState("closed");
    };
    document.addEventListener("mousedown", close, true);
    document.addEventListener("keydown", close, true);
    return () => {
      document.removeEventListener("mousedown", close, true);
      document.removeEventListener("keydown", close, true);
    };
  }, [state, id]);

  if (!on) return <>{children}</>;

  const open = (to: "hover" | "card") => {
    setWanted(true);
    setState((s) => (s === "card" ? s : to));
  };
  return (
    <>
      <span
        ref={ref}
        role="button"
        tabIndex={0}
        data-term={id}
        className={cn(
          "cursor-help underline decoration-dotted decoration-from-font underline-offset-[3px] decoration-muted-foreground/70 hover:decoration-foreground",
          className,
        )}
        onMouseEnter={() => {
          setWanted(true);
          window.clearTimeout(timer.current);
          timer.current = window.setTimeout(() => open("hover"), HOVER_MS);
        }}
        onMouseLeave={() => {
          window.clearTimeout(timer.current);
          setState((s) => (s === "hover" ? "closed" : s));
        }}
        onClick={(e) => {
          e.stopPropagation();
          e.preventDefault();
          window.clearTimeout(timer.current);
          if (state === "card") setState("closed");
          else open("card");
        }}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            e.stopPropagation();
            open("card");
          }
        }}
      >
        {children}
      </span>
      {state !== "closed" && g && ref.current && (
        <TermPopover anchor={ref.current} entry={g[id]} card={state === "card"} onClose={() => setState("closed")} />
      )}
    </>
  );
}

function TermPopover({ anchor, entry, card, onClose }: { anchor: HTMLElement; entry: GlossaryEntry; card: boolean; onClose: () => void }) {
  const r = anchor.getBoundingClientRect();
  const width = card ? 340 : 260;
  const left = Math.max(8, Math.min(r.left, window.innerWidth - width - 8));
  const below = r.bottom + 6;
  const above = window.innerHeight - r.top + 6;
  const placeAbove = r.bottom > window.innerHeight * 0.6;
  const g = useGlossary();
  return createPortal(
    <div
      id={card ? `term-card-${entry.id}` : undefined}
      role={card ? "dialog" : "tooltip"}
      aria-label={entry.term}
      data-testid={card ? "term-card" : "term-hover"}
      className="fixed z-[70] rounded-lg border border-border-strong bg-popover p-3 text-[12.5px] leading-relaxed text-popover-foreground shadow-popover"
      style={{ left, width, ...(placeAbove ? { bottom: above } : { top: below }) }}
      onMouseDown={(e) => e.stopPropagation()}
    >
      <div className="mb-1 font-semibold">{entry.term}</div>
      <div>{entry.short}</div>
      {card && (
        <>
          <div className="mt-2 text-[11px] font-semibold text-faint-foreground">{tr("novice.termExample")}</div>
          <div className="text-muted-foreground">{entry.example}</div>
          {entry.project.length > 0 && (
            <>
              <div className="mt-2 text-[11px] font-semibold text-faint-foreground">{tr("novice.termInProject")}</div>
              <ul className="flex flex-col gap-0.5 text-muted-foreground">
                {entry.project.map((p) => (
                  <li key={p.tool}>
                    <span className="font-medium text-foreground">{p.tool}</span>: {p.text}
                  </li>
                ))}
              </ul>
            </>
          )}
          <div className="mt-2 flex flex-wrap items-center gap-x-2 gap-y-1 border-t border-border pt-2 text-[12px]">
            {entry.see.length > 0 && <span className="text-faint-foreground">{tr("novice.termSee")}</span>}
            {entry.see.map((s) => (
              <button
                key={s}
                className="text-primary hover:underline"
                onClick={() => {
                  onClose();
                  useNovice.getState().openGlossary(s);
                }}
              >
                {g?.[s].term ?? s}
              </button>
            ))}
            <button
              className="ml-auto text-primary hover:underline"
              onClick={() => {
                onClose();
                useNovice.getState().openGlossary(entry.id);
              }}
            >
              {tr("novice.termOpenGlossary")}
            </button>
          </div>
        </>
      )}
    </div>,
    document.body,
  );
}

/**
 * A row of the glossary words a place uses ("相关的词：主键 · 外键"), each a [`Term`]. Shown only
 * with the glossary on; loads the glossary (a static file) when it first renders.
 */
export function RelatedTerms({ ids, className }: { ids: TermId[]; className?: string }) {
  const on = useNovice(glossaryOn);
  const g = useGlossary(on && ids.length > 0);
  if (!on || !g || ids.length === 0) return null;
  return (
    <div className={cn("flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[12px] text-muted-foreground", className)} data-testid="related-terms">
      <span className="text-faint-foreground">{tr("novice.relatedTerms")}</span>
      {ids.map((id, i) => (
        <span key={id}>
          <Term id={id}>{g[id].term}</Term>
          {i < ids.length - 1 && <span className="ml-2 text-faint-foreground">·</span>}
        </span>
      ))}
    </div>
  );
}
