import { AlertTriangle, Lightbulb, ShieldAlert, ShieldCheck, ShieldOff } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { create } from "zustand";

import { HOLD_DIALOG_MS, useClickHold } from "@/hooks/useClickHold";
import { Button } from "./button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "./dialog";
import { Input } from "./input";
import { ProdBadge } from "./toolbar";
import { confirmSummaryShown, useNovice } from "@/stores/novice";
import { RelatedTerms } from "@/components/novice/Term";
import type { TermId } from "@/i18n/glossary";
import { joinSentences, tr, trx } from "@/i18n";

export interface ConfirmOptions {
  title: string;
  message: string;
  /** Shown in a monospace block: the statement, command or key concerned. */
  detail?: string;
  /** The button: the action itself (Delete, Run Anyway, Close), never "OK" (docs/i18n-glossary.md). */
  confirmLabel: string;
  /** The other button when it does something else than calling off ("Cancel" when left out). */
  cancelLabel?: string;
  /** "danger": red button, Cancel focused. "prod": also shows the production badge. */
  tone?: "default" | "danger" | "prod";
  /** The confirm button stays disabled until this text (a table name) is typed. */
  typeToConfirm?: string;
  /** What `typeToConfirm` is, before it in the label ("输入表名"). */
  typeLabel?: string;
  /** A list of statements, each with what is risky about it (shown instead of `detail`). */
  items?: { text: string; notes: string[] }[];
  /** Items past this many are folded (all of them stay listed, one click away). */
  foldItemsAfter?: number;
  /** An option to tick (unticked at first); `warning` shows while it is ticked. */
  checkbox?: { label: string; warning?: string };
  /** A second option to tick (unticked at first), under the first. */
  checkbox2?: { label: string; warning?: string };
  /** 1.12.0: what is backed up first ("改之前会先备份 orders（1.2 MB）"), one line each. */
  backup?: BackupLine[];
  /** 1.15.0: Cancel has the focus at first, so Enter doesn't go ahead (the red tones do this too). */
  focusCancel?: boolean;
  /** 1.15.0: the plain summary's first sentence, when the caller knows it ("会删掉 25 行").
   *  null: no such line, since it changes no data (quitting while a file is written). */
  summary?: string | null;
}

/**
 * 大白话 (1.15.0): a line at the top of a confirmation saying, plainly, what is about to happen
 * and what protects you. Only added; everything the dialog said before is still there.
 */
export function confirmSummary(o: Pick<ConfirmOptions, "tone" | "backup" | "typeToConfirm" | "summary">): string | null {
  const parts: string[] = [];
  if (o.summary) parts.push(o.summary);
  if (o.tone === "prod") parts.push(tr("plain.confirmProd"));
  else if (o.tone === "danger" && !o.summary && o.summary !== null) parts.push(tr("plain.confirmDanger"));
  // It can't be told yet how it's backed up: asked when it runs, not "won't be backed up". Known
  // not to be possible (the reason names what): said so, not "can't be decided yet".
  const asks = o.backup?.filter((b) => b.asks) ?? [];
  if (asks.length > 0) parts.push(tr(asks.every((b) => b.cantBackUp) ? "plain.confirmCantBackUp" : "plain.confirmBackupAsks"));
  // Backed up, with what isn't listed below: "a mistake can be undone" only for the rest.
  else if (o.backup?.some((b) => b.tone === "ok")) parts.push(tr(o.backup.some((b) => b.lost) ? "plain.confirmBackedUpExceptLost" : "plain.confirmBackedUp"));
  else if (o.backup?.length) parts.push(tr("plain.confirmNotBackedUp"));
  if (o.typeToConfirm) parts.push(tr("plain.confirmTypeName"));
  return parts.length ? joinSentences(parts) : null;
}

/** The glossary words a confirmation's summary leans on. */
function summaryTerms(o: Pick<ConfirmOptions, "tone" | "backup">): TermId[] {
  const out: TermId[] = [];
  if (o.tone === "prod") out.push("production");
  if (o.backup?.length) out.push("backup");
  return out;
}

interface ConfirmState {
  current: (ConfirmOptions & { resolve: (ok: boolean, checked: boolean, checked2: boolean) => void }) | null;
}

const useConfirm = create<ConfirmState>(() => ({ current: null }));

/** Asks inside the app window (no system dialog). Resolves `true` on confirm. */
export function confirmAction(opts: ConfirmOptions): Promise<boolean> {
  return new Promise((resolve) => {
    useConfirm.getState().current?.resolve(false, false, false);
    useConfirm.setState({ current: { ...opts, resolve: (ok) => resolve(ok) } });
  });
}

/** Like [`confirmAction`], with the state of its `checkbox`. */
export function confirmWithOption(opts: ConfirmOptions): Promise<{ ok: boolean; checked: boolean; checked2: boolean }> {
  return new Promise((resolve) => {
    useConfirm.getState().current?.resolve(false, false, false);
    useConfirm.setState({ current: { ...opts, resolve: (ok, checked, checked2) => resolve({ ok, checked, checked2 }) } });
  });
}

/** `asks`: asked about when it runs; `cantBackUp`: that is because it can't be backed up (the line
 *  says what); `lost`: what the line names isn't in the backup and is gone for good. */
export type BackupLine = { text: string; tone: "ok" | "warn" | "off"; asks?: boolean; cantBackUp?: boolean; lost?: boolean };

/** 1.12.0: what is backed up before the change, one line each (confirmations). */
export function BackupLines({ lines, className }: { lines: BackupLine[]; className?: string }) {
  if (lines.length === 0) return null;
  return (
    <div className={`flex flex-col gap-1 text-xs ${className ?? ""}`}>
      {lines.map((l, i) => (
        <div key={i} className={`flex items-start gap-1.5 ${l.tone === "warn" ? "text-warning" : "text-muted-foreground"}`}>
          {l.tone === "ok" ? <ShieldCheck className="mt-px size-3.5 shrink-0" /> : l.tone === "warn" ? <ShieldAlert className="mt-px size-3.5 shrink-0" /> : <ShieldOff className="mt-px size-3.5 shrink-0" />}
          {/* A long name without spaces wraps where it must, instead of running out of the window. */}
          <span className="min-w-0 [overflow-wrap:anywhere]">{l.text}</span>
        </div>
      ))}
    </div>
  );
}

function ItemRow({ it }: { it: { text: string; notes: string[] } }) {
  // Long statements show four lines; the rest is one click away, never hidden for good.
  const [open, setOpen] = useState(false);
  const [clipped, setClipped] = useState(false);
  const pre = useRef<HTMLPreElement>(null);
  useLayoutEffect(() => {
    const el = pre.current;
    if (el && !open) setClipped(el.scrollHeight > el.clientHeight + 1);
  }, [it.text, open]);
  return (
    <li className="rounded-md border border-border bg-muted px-2.5 py-2">
      <pre ref={pre} className={`selectable font-mono text-[11.5px] break-all whitespace-pre-wrap${open ? "" : " line-clamp-4"}`}>
        {it.text}
      </pre>
      {(clipped || open) && (
        <button type="button" className="mt-1 text-xs text-primary hover:underline" onClick={() => setOpen((o) => !o)}>
          {open ? tr("common.showLess") : tr("common.showAll")}
        </button>
      )}
      {it.notes.map((n, k) => (
        <div key={k} className="mt-1 flex items-start gap-1 text-xs text-destructive">
          <AlertTriangle className="mt-0.5 size-3 shrink-0" />
          <span>{n}</span>
        </div>
      ))}
    </li>
  );
}

/**
 * The least height of a box that scrolls in a confirmation when the window is short of room:
 * `least(box)`, followed as what is in it changes size (a statement opened with Show All, lines
 * wrapping again). Without it such a box gives way first, down to nothing. A callback ref: the
 * dialog's content is mounted after the host renders.
 */
function useLeastHeight<T extends HTMLElement>(least: (box: T) => number, key: unknown) {
  const [px, setPx] = useState<number>();
  const sizes = useRef<ResizeObserver | null>(null);
  const ref = useCallback(
    (box: T | null) => {
      sizes.current?.disconnect();
      sizes.current = null;
      if (!box) return;
      // Not rounded: a list with room to spare stays exactly as tall as what is in it.
      const measure = () => setPx(least(box));
      measure();
      sizes.current = new ResizeObserver(measure);
      for (const child of Array.from(box.children)) sizes.current.observe(child);
    },
    // A new confirmation is measured again.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [least, key],
  );
  return [ref, px] as const;
}

/** An element's height as laid out: not scaled by the dialog's opening animation, as its
 *  `getBoundingClientRect()` is. */
const laidOut = (el: Element | null) => (el ? parseFloat(getComputedStyle(el).height) || 0 : 0);
/** The first statement with the lines under it in full (up to 40% of the window). */
const firstItem = (list: HTMLElement) => Math.min(laidOut(list.firstElementChild), window.innerHeight * 0.4);
/** The backup lines, up to four lines' worth. */
const fewLines = (box: HTMLElement) => Math.min(laidOut(box.firstElementChild), 64);

export function ConfirmHost() {
  const current = useConfirm((s) => s.current);
  const summaryOn = useNovice(confirmSummaryShown);
  const summary = current && summaryOn ? confirmSummary(current) : null;
  const cancelRef = useRef<HTMLButtonElement>(null);
  const okRef = useRef<HTMLButtonElement>(null);
  const typedRef = useRef<HTMLInputElement>(null);
  const [typed, setTyped] = useState("");
  const [checked, setChecked] = useState(false);
  const [checked2, setChecked2] = useState(false);
  const [itemsRef, itemsLeast] = useLeastHeight<HTMLOListElement>(firstItem, current);
  const [backupRef, backupLeast] = useLeastHeight<HTMLDivElement>(fewLines, current);
  const finish = (ok: boolean) => {
    current?.resolve(ok, checked, checked2);
    useConfirm.setState({ current: null });
  };
  const risky = current?.tone === "danger" || current?.tone === "prod";
  const blocked = !!current?.typeToConfirm && typed !== current.typeToConfirm;
  // One confirmation can follow another at once (a dangerous statement, then production), its
  // button where the last one's was: a second click meant for the first doesn't confirm it.
  const okHold = useClickHold(current, HOLD_DIALOG_MS);

  useEffect(() => {
    setTyped("");
    setChecked(false);
    setChecked2(false);
    if (!current) return;
    requestAnimationFrame(() => (current.typeToConfirm ? typedRef : risky || current.focusCancel ? cancelRef : okRef).current?.focus());
  }, [current, risky]);

  return (
    <Dialog open={!!current} onOpenChange={(o) => !o && finish(false)}>
      {current && (
        // Never taller than the window. When it is short of room, the statements and the backup
        // lines scroll, each keeping some height (one statement with its reasons stays in view);
        // the name to type and the options keep theirs. The title and the buttons stay in view:
        // when even that much doesn't fit, what is between them scrolls as a whole.
        <DialogContent className={`flex max-h-[calc(100vh-24px)] flex-col ${current.items ? "max-w-[560px]" : "max-w-[440px]"}`} hideClose onOpenAutoFocus={(e) => e.preventDefault()}>
          <DialogHeader className="shrink-0 pb-0">
            <DialogTitle className="flex items-center gap-2">
              {risky && <AlertTriangle className="size-4 text-destructive" />}
              {current.title}
              {current.tone === "prod" && (
                <ProdBadge />
              )}
            </DialogTitle>
          </DialogHeader>
          <div className="flex min-h-0 flex-col overflow-y-auto" data-testid="confirm-body">
            <div className="flex shrink-0 flex-col gap-1 px-5 pt-1 pb-3">
              {summary && (
                <div className="mt-1 flex items-start gap-1.5 rounded-md bg-muted px-2.5 py-1.5 text-[12.5px] leading-relaxed" data-testid="confirm-summary">
                  <Lightbulb className="mt-0.5 size-3.5 shrink-0 text-warning" />
                  <span className="min-w-0">
                    {summary}
                    <RelatedTerms ids={summaryTerms(current)} className="mt-1" />
                  </span>
                </div>
              )}
              <DialogDescription className="text-[12.5px] leading-relaxed whitespace-pre-line text-foreground/80">
                {current.message}
              </DialogDescription>
            </div>
            {current.items && (
              <ol ref={itemsRef} style={{ minHeight: itemsLeast }} className="mx-5 mb-4 flex max-h-72 min-h-0 flex-col gap-2 overflow-auto" data-testid="confirm-items">
                {current.items.slice(0, current.foldItemsAfter ?? current.items.length).map((it, i) => (
                  <ItemRow key={i} it={it} />
                ))}
                {current.foldItemsAfter != null && current.items.length > current.foldItemsAfter && (
                  <details className="text-xs">
                    <summary className="cursor-default py-1 text-muted-foreground select-none">
                      {tr("common.moreShowAll", { moreCount: current.items.length - current.foldItemsAfter })}</summary>
                    <ol className="mt-1 flex flex-col gap-2">
                      {current.items.slice(current.foldItemsAfter).map((it, i) => (
                        <ItemRow key={i} it={it} />
                      ))}
                    </ol>
                  </details>
                )}
              </ol>
            )}
            {current.backup && current.backup.length > 0 && (
              <div ref={backupRef} style={{ minHeight: backupLeast }} className="mx-5 mb-3 min-h-0 overflow-y-auto" data-testid="confirm-backup">
                <BackupLines lines={current.backup} />
              </div>
            )}
            {current.detail && !current.items && (
              <pre className="selectable mx-5 mb-4 max-h-48 min-h-16 overflow-auto rounded-md border border-border bg-muted px-2.5 py-2 font-mono text-[11.5px] break-all whitespace-pre-wrap">
                {current.detail}
              </pre>
            )}
            {current.typeToConfirm && (
              <form
                className="mx-5 mb-4 flex shrink-0 flex-col gap-1.5"
                onSubmit={(e) => {
                  e.preventDefault();
                  if (!blocked) finish(true);
                }}
              >
                <label className="text-xs text-muted-foreground">
                  {trx("common.confirm", { typeLabel: current.typeLabel ?? tr("common.typeTableName"), typeToConfirm: <span className="selectable font-mono font-medium text-foreground">{current.typeToConfirm}</span> })}</label>
                <Input
                  ref={typedRef}
                  value={typed}
                  spellCheck={false}
                  autoComplete="off"
                  className="font-mono text-xs"
                  onChange={(e) => setTyped(e.target.value)}
                />
              </form>
            )}
            {current.checkbox && (
              <div className="mx-5 mb-4 flex shrink-0 flex-col gap-1">
                <label className="flex items-center gap-2 text-xs">
                  <input type="checkbox" className="size-3.5 accent-primary" checked={checked} onChange={(e) => setChecked(e.target.checked)} />
                  {current.checkbox.label}
                </label>
                {checked && current.checkbox.warning && (
                  <div className="flex items-start gap-1 text-xs text-destructive">
                    <AlertTriangle className="mt-0.5 size-3 shrink-0" />
                    <span>{current.checkbox.warning}</span>
                  </div>
                )}
              </div>
            )}
            {current.checkbox2 && (
              <div className="mx-5 mb-4 flex shrink-0 flex-col gap-1">
                <label className="flex items-center gap-2 text-xs">
                  <input type="checkbox" className="size-3.5 accent-primary" checked={checked2} onChange={(e) => setChecked2(e.target.checked)} />
                  {current.checkbox2.label}
                </label>
                {checked2 && current.checkbox2.warning && (
                  <div className="flex items-start gap-1 text-xs text-destructive">
                    <AlertTriangle className="mt-0.5 size-3 shrink-0" />
                    <span>{current.checkbox2.warning}</span>
                  </div>
                )}
              </div>
            )}
          </div>
          <DialogFooter className="shrink-0">
            <Button ref={cancelRef} variant="secondary" onClick={() => finish(false)}>
              {current.cancelLabel ?? tr("tabs.cancel")}</Button>
            <Button ref={okRef} variant={risky ? "destructive" : "default"} disabled={blocked} hold={okHold} onClick={() => finish(true)}>
              {current.confirmLabel}
            </Button>
          </DialogFooter>
        </DialogContent>
      )}
    </Dialog>
  );
}

/** Confirmation for a write on a production connection; resolves `true` right away elsewhere. */
export function confirmProdWrite(prod: boolean, what: string, detail?: string): Promise<boolean> {
  if (!prod) return Promise.resolve(true);
  return confirmAction({
    title: tr("common.writeProductionDatabase"),
    message: tr("common.connectionMarkedProductionSureWant", { what }),
    detail,
    confirmLabel: tr("common.run"),
    tone: "prod",
  });
}

// ---- Text prompt -----------------------------------------------------------------------

export interface PromptOptions {
  title: string;
  message?: string;
  label: string;
  initial?: string;
  placeholder?: string;
  /** The button: the action itself, never "OK". */
  confirmLabel: string;
  mono?: boolean;
  /** Quick values shown as buttons under the field. */
  presets?: { label: string; value: string }[];
  /** Returns an error message, or null when the value is fine. */
  validate?: (value: string) => string | null;
}

interface PromptState {
  current: (PromptOptions & { resolve: (value: string | null) => void }) | null;
}

const usePrompt = create<PromptState>(() => ({ current: null }));

/** Asks for one line of text inside the app window. Resolves `null` on cancel. */
export function promptText(opts: PromptOptions): Promise<string | null> {
  return new Promise((resolve) => {
    usePrompt.getState().current?.resolve(null);
    usePrompt.setState({ current: { ...opts, resolve } });
  });
}

export function PromptHost() {
  const current = usePrompt((s) => s.current);
  return (
    <Dialog open={!!current} onOpenChange={(o) => !o && current && finishPrompt(current, null)}>
      {current && <PromptBody key={current.title + (current.initial ?? "")} current={current} />}
    </Dialog>
  );
}

function finishPrompt(current: NonNullable<PromptState["current"]>, value: string | null) {
  current.resolve(value);
  usePrompt.setState({ current: null });
}

function PromptBody({ current }: { current: NonNullable<PromptState["current"]> }) {
  const [value, setValue] = useState(current.initial ?? "");
  const [touched, setTouched] = useState(false);
  const error = current.validate?.(value) ?? null;
  const submit = () => {
    setTouched(true);
    if (!error) finishPrompt(current, value);
  };
  return (
    <DialogContent className="max-w-[440px]" hideClose>
      <DialogHeader>
        <DialogTitle>{current.title}</DialogTitle>
        {current.message ? (
          <DialogDescription className="text-[12.5px] leading-relaxed text-foreground/80">{current.message}</DialogDescription>
        ) : (
          <DialogDescription className="sr-only">{current.label}</DialogDescription>
        )}
      </DialogHeader>
      <form
        className="flex flex-col gap-1.5 px-5 pb-4"
        onSubmit={(e) => {
          e.preventDefault();
          submit();
        }}
      >
        <label className="text-xs text-muted-foreground">{current.label}</label>
        <Input
          autoFocus
          value={value}
          placeholder={current.placeholder}
          className={current.mono ? "font-mono text-xs" : undefined}
          onChange={(e) => setValue(e.target.value)}
          onFocus={(e) => e.currentTarget.select()}
        />
        {current.presets && (
          <div className="flex flex-wrap gap-1 pt-0.5">
            {current.presets.map((p) => (
              <button
                key={p.label}
                type="button"
                onClick={() => setValue(p.value)}
                className="rounded-md border border-border px-2 py-0.5 text-[11.5px] text-muted-foreground hover:bg-hover hover:text-foreground"
              >
                {p.label}
              </button>
            ))}
          </div>
        )}
        {touched && error && <span className="text-xs text-destructive">{error}</span>}
      </form>
      <DialogFooter>
        <Button variant="secondary" onClick={() => finishPrompt(current, null)}>
          {tr("tabs.cancel")}</Button>
        <Button onClick={submit}>{current.confirmLabel}</Button>
      </DialogFooter>
    </DialogContent>
  );
}
