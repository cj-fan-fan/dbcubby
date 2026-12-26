import { AlertTriangle, CircleStop, Sparkles } from "lucide-react";

import { useId, useState } from "react";

import { CopyRaw, PlainBox, PlainLine, usePlain, usePlainMode } from "@/components/novice/PlainError";
import { lostConnection, notStopped } from "@/lib/plain/classify";
import { cn } from "@/lib/utils";
import type { TabError } from "@/stores/tabs";
import { tr } from "@/i18n";

const KIND_TITLE: Record<string, string> = {
  get connection() { return tr("tabs.couldntConnect"); },
  get query() { return tr("tabs.queryFailed"); },
  get config() { return tr("tabs.configurationError"); },
  get unsupported() { return tr("tabs.notSupportedYet"); },
  get keychain() { return tr("tabs.keychainError"); },
  get internal() { return tr("tabs.internalError"); },
};

/** The panel's title: by the error's kind; by itself a dropped connection (it was there), and a
 *  write that may still be running. */
export function titleOf(error: Pick<TabError, "kind" | "code">): string {
  if (notStopped(error.code)) return tr("tabs.notStopped");
  if (lostConnection(error.code)) return tr("tabs.connectionLost");
  return KIND_TITLE[error.kind] ?? tr("tabs.somethingWentWrong");
}

/** Readable error: message, code, server detail / hint, and where it happened. */
export function ErrorPanel({
  error,
  location,
  onLocate,
  onFix,
  title,
  connId,
}: {
  error: TabError;
  location?: { line: number; col: number } | null;
  onLocate?: () => void;
  /** 出错了帮我改 (1.9.0): the AI suggests a fix as a diff in the editor. */
  onFix?: () => void;
  /** Replaces the title that comes from the error's kind. */
  title?: string;
  /** The connection (for the plain explanation); default: the active tab's. */
  connId?: string | null;
}) {
  // Stopped by the user: not an error, so no red.
  const stopped = !!error.cancelled;
  // 大白话 (1.15.0): simple mode leads with the explanation and keeps this panel under 详细信息.
  const plain = usePlain(error, connId);
  const plainMode = usePlainMode();
  const [open, setOpen] = useState(false);
  const detailsId = useId();
  if (plain && plainMode === "lead") {
    return (
      <div className="flex h-full items-start justify-center overflow-auto p-6">
        <div className="w-full max-w-2xl rounded-lg border border-destructive/30 bg-destructive/[0.06] p-4">
          <div className="flex items-center gap-2 text-[13px] font-semibold text-destructive">
            <AlertTriangle className="size-4" />
            {title ?? titleOf(error)}
          </div>
          <PlainBox plain={plain} className="mt-3" />
          <div className="mt-3 flex items-center gap-4">
            <button className="text-xs text-primary hover:underline" aria-expanded={open} aria-controls={detailsId} onClick={() => setOpen(!open)} data-testid="plain-details">
              {open ? tr("plain.hideDetails") : tr("plain.details")}
            </button>
            <CopyRaw error={error} />
            {onFix && (
              <button className="flex items-center gap-1 text-xs text-primary hover:underline" onClick={onFix} title={tr("tabs.sendStatementErrorAIFix")}>
                <Sparkles className="size-3" />
                {tr("tabs.fixError")}
              </button>
            )}
          </div>
          <PlainDetails id={detailsId} error={error} open={open} location={location} onLocate={onLocate} />
        </div>
      </div>
    );
  }
  return (
    <div className="flex h-full items-start justify-center overflow-auto p-6">
      <div
        className={cn(
          "w-full max-w-2xl rounded-lg border p-4",
          stopped ? "border-border bg-muted/60" : "border-destructive/30 bg-destructive/[0.06]",
        )}
      >
        <div
          className={cn(
            "flex items-center gap-2 text-[13px] font-semibold",
            stopped ? "text-foreground" : "text-destructive",
          )}
        >
          {stopped ? <CircleStop className="size-4 text-muted-foreground" /> : <AlertTriangle className="size-4" />}
          {stopped ? tr("tabs.stopped") : (title ?? titleOf(error))}
          {/* Not run because the backup question was cancelled: the words say so, the code means
              nothing to the reader (copied with the details all the same). */}
          {error.code && error.code !== "BACKUP_NOT_RUN" && (
            <span
              className={cn(
                "rounded px-1.5 font-mono text-[11px] font-normal",
                stopped ? "bg-active text-muted-foreground" : "bg-destructive/10",
              )}
            >
              {error.code}
            </span>
          )}
        </div>
        <p className="selectable mt-2 font-mono text-[12.5px] leading-relaxed break-words whitespace-pre-wrap text-foreground">
          {error.message}
        </p>
        {error.detail && (
          <p className="selectable mt-2 text-xs break-words whitespace-pre-wrap text-muted-foreground">
            <span className="font-medium">{tr("tabs.details")}</span>
            {error.detail}
          </p>
        )}
        {error.hint && (
          <p className="selectable mt-1 text-xs break-words whitespace-pre-wrap text-muted-foreground">
            <span className="font-medium">{tr("tabs.hint")}</span>
            {error.hint}
          </p>
        )}
        {plain && plainMode === "line" && <PlainLine plain={plain} className="mt-3" />}
        {(location || onFix) && (
          <div className="mt-3 flex items-center gap-4">
            {location && (
              <button className="text-xs text-primary hover:underline" onClick={onLocate}>
                {tr("tabs.goLineColumn", { line: location.line, col: location.col })}</button>
            )}
            {onFix && (
              <button
                className="flex items-center gap-1 text-xs text-primary hover:underline"
                onClick={onFix}
                title={tr("tabs.sendStatementErrorAIFix")}
              >
                <Sparkles className="size-3" />
                {tr("tabs.fixError")}</button>
            )}
          </div>
        )}
      </div>
    </div>
  );
}

/** Simple mode's 「详细信息」: the original error. Collapsed, it is still there for screen readers
 *  (visually hidden, without the buttons, so nothing invisible takes the focus). */
export function PlainDetails({ id, error, open, location, onLocate }: { id?: string; error: TabError; open: boolean; location?: { line: number; col: number } | null; onLocate?: () => void }) {
  return (
    <div id={id} data-testid="plain-raw" className={open ? "mt-2 rounded-md border border-border bg-background/60 p-3" : "sr-only"}>
      <RawError error={error} location={open ? location : null} onLocate={onLocate} />
    </div>
  );
}

/** The original error (code, message, detail, hint, position) under 「详细信息」. */
function RawError({ error, location, onLocate }: { error: TabError; location?: { line: number; col: number } | null; onLocate?: () => void }) {
  const context = typeof error.data?.context === "string" ? error.data.context : null;
  return (
    <>
      {error.code && <span className="rounded bg-destructive/10 px-1.5 font-mono text-[11px]">{error.code}</span>}
      <p className="selectable mt-1 font-mono text-[12.5px] leading-relaxed break-words whitespace-pre-wrap text-foreground">{error.message}</p>
      {error.detail && (
        <p className="selectable mt-2 text-xs break-words whitespace-pre-wrap text-muted-foreground">
          <span className="font-medium">{tr("tabs.details")}</span>
          {error.detail}
        </p>
      )}
      {error.hint && (
        <p className="selectable mt-1 text-xs break-words whitespace-pre-wrap text-muted-foreground">
          <span className="font-medium">{tr("tabs.hint")}</span>
          {error.hint}
        </p>
      )}
      {context && (
        <p className="selectable mt-1 text-xs break-words whitespace-pre-wrap text-muted-foreground" data-testid="plain-raw-context">
          {context}
        </p>
      )}
      {error.position !== undefined && error.position !== null && (
        <p className="mt-1 text-xs text-muted-foreground" data-testid="plain-raw-position">
          {tr("plain.position", { n: error.position })}
        </p>
      )}
      {location && (
        <button className="mt-2 text-xs text-primary hover:underline" onClick={onLocate}>
          {tr("tabs.goLineColumn", { line: location.line, col: location.col })}
        </button>
      )}
    </>
  );
}
