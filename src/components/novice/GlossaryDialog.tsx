// 术语表 (1.15.0): every term in one searchable list (Help › Glossary, ⌘K, the simple home page,
// "Open the glossary" on a term's card). Static texts; nothing is fetched.
import { BookOpen, Search } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";

import { Dialog, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { type Glossary, type GlossaryEntry, loadGlossary, type TermId, useGlossary } from "@/i18n/glossary";
import { tr, useLang } from "@/i18n";
import { cn } from "@/lib/utils";
import { useNovice } from "@/stores/novice";

/**
 * Whether an entry matches every word of the search. `alt` is the same entry in English, so
 * English words (lock, foreign key, primary key…) find it in the Chinese list too.
 */
export function matches(e: GlossaryEntry, q: string, alt?: GlossaryEntry): boolean {
  if (!q) return true;
  const texts = (x: GlossaryEntry) => [x.term, x.short, x.example, ...x.project.map((p) => `${p.tool} ${p.text}`)];
  const hay = [...texts(e), ...(alt ? [alt.term, alt.short] : [])].join("\n").toLowerCase();
  return q
    .toLowerCase()
    .split(/\s+/)
    .filter(Boolean)
    .every((w) => hay.includes(w));
}

/** ↑ / ↓ in the search box: the entry before / after `current` in the list (stays at the ends). */
export function step(list: readonly GlossaryEntry[], current: TermId | undefined, delta: 1 | -1): TermId | undefined {
  if (list.length === 0) return undefined;
  const i = list.findIndex((e) => e.id === current);
  const next = i < 0 ? (delta > 0 ? 0 : list.length - 1) : Math.min(list.length - 1, Math.max(0, i + delta));
  return list[next]?.id;
}

export default function GlossaryDialog() {
  const open = useNovice((s) => s.glossaryOpen);
  const close = useNovice((s) => s.closeGlossary);
  const g = useGlossary(open !== null);
  // The English glossary too (not in an English interface): English words search the list.
  const lang = useLang();
  const [english, setEnglish] = useState<Glossary | null>(null);
  useEffect(() => {
    if (open === null || lang === "en" || english) return;
    let live = true;
    loadGlossary("en").then(
      (x) => live && setEnglish(x),
      () => {},
    );
    return () => {
      live = false;
    };
  }, [open, lang, english]);
  const listRef = useRef<HTMLDivElement>(null);
  const [q, setQ] = useState("");
  const [sel, setSel] = useState<TermId | null>(null);
  const detail = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (open) {
      setSel((open.term as TermId | null) ?? null);
      setQ("");
    }
  }, [open]);
  useEffect(() => {
    detail.current?.scrollTo({ top: 0 });
  }, [sel]);

  const list = useMemo(() => (g ? Object.values(g).filter((e) => matches(e, q, lang === "en" ? undefined : english?.[e.id])) : []), [g, q, lang, english]);
  const shown: GlossaryEntry | undefined = g ? ((sel && list.some((e) => e.id === sel) ? g[sel] : undefined) ?? list[0]) : undefined;
  useEffect(() => {
    listRef.current?.querySelector('[aria-selected="true"]')?.scrollIntoView?.({ block: "nearest" });
  }, [shown?.id]);
  const onKey = (e: React.KeyboardEvent) => {
    // Choosing a word in an input method (Pinyin…): ↑↓ and Enter are for its candidates. Safari's
    // engine sends the Enter that ends it with keyCode 229 and isComposing already false.
    if (e.nativeEvent.isComposing || e.keyCode === 229) return;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const next = step(list, shown?.id, e.key === "ArrowDown" ? 1 : -1);
      if (next) setSel(next);
    } else if (e.key === "Enter" && shown) {
      // Opens the highlighted entry: kept when the search changes, and the explanation gets the
      // focus (read by screen readers, scrolled with the keys).
      e.preventDefault();
      setSel(shown.id);
      detail.current?.focus();
    }
  };

  return (
    <Dialog open={open !== null} onOpenChange={(o) => !o && close()}>
      <DialogContent className="flex h-[min(560px,80vh)] max-w-[760px] flex-col gap-3 p-5" data-testid="glossary-dialog">
        <div>
          <DialogTitle className="flex items-center gap-2">
            <BookOpen className="size-4 text-muted-foreground" />
            {tr("novice.glossaryTitle")}
          </DialogTitle>
          <DialogDescription>{tr("novice.glossaryLead")}</DialogDescription>
        </div>
        <div className="relative">
          <Search className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-faint-foreground" />
          <Input
            autoFocus
            value={q}
            onChange={(e) => setQ(e.target.value)}
            onKeyDown={onKey}
            aria-controls="glossary-list"
            aria-activedescendant={shown ? `glossary-${shown.id}` : undefined}
            placeholder={tr("novice.glossarySearch")}
            className="pl-8"
            aria-label={tr("novice.glossarySearch")}
          />
        </div>
        <div className="flex min-h-0 flex-1 gap-3">
          <div ref={listRef} id="glossary-list" className="w-[200px] shrink-0 overflow-y-auto rounded-md border border-border p-1" role="listbox" aria-label={tr("novice.glossaryTitle")}>
            {list.map((e) => (
              <button
                key={e.id}
                id={`glossary-${e.id}`}
                tabIndex={-1}
                role="option"
                aria-selected={shown?.id === e.id}
                className={cn(
                  "block w-full truncate rounded px-2 py-1 text-left text-[13px] hover:bg-hover",
                  shown?.id === e.id && "bg-selection text-foreground",
                )}
                onClick={() => setSel(e.id)}
              >
                {e.term}
              </button>
            ))}
            {g && list.length === 0 && <div className="px-2 py-3 text-xs text-muted-foreground">{tr("novice.glossaryNone")}</div>}
          </div>
          <div ref={detail} tabIndex={-1} className="min-w-0 flex-1 overflow-y-auto pr-1 text-[13px] leading-relaxed outline-none" data-testid="glossary-entry">
            {shown && (
              <>
                <h3 className="mb-1 text-[15px] font-semibold">{shown.term}</h3>
                <p>{shown.short}</p>
                <div className="mt-3 text-[11px] font-semibold text-faint-foreground">{tr("novice.termExample")}</div>
                <p className="text-muted-foreground">{shown.example}</p>
                {shown.project.length > 0 && (
                  <>
                    <div className="mt-3 text-[11px] font-semibold text-faint-foreground">{tr("novice.termInProject")}</div>
                    <ul className="flex flex-col gap-1 text-muted-foreground">
                      {shown.project.map((p) => (
                        <li key={p.tool}>
                          <span className="font-medium text-foreground">{p.tool}</span>: {p.text}
                        </li>
                      ))}
                    </ul>
                  </>
                )}
                {shown.see.length > 0 && g && (
                  <div className="mt-3 flex flex-wrap items-center gap-2 border-t border-border pt-2 text-[12px]">
                    <span className="text-faint-foreground">{tr("novice.termSee")}</span>
                    {shown.see.map((s) => (
                      <button
                        key={s}
                        className="text-primary hover:underline"
                        onClick={() => {
                          setQ("");
                          setSel(s);
                        }}
                      >
                        {g[s].term}
                      </button>
                    ))}
                  </div>
                )}
              </>
            )}
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}
