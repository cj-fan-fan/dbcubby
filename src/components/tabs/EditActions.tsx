// The editing part of a toolbar, shared by table tabs and query results: undo / redo,
// "N 处改动", preview, discard, save; and the banner of a failed save.
import { AlertTriangle, Crosshair, FileCode2, Loader2, Redo2, Save, Undo2, X } from "lucide-react";

import { useId, useState } from "react";

import { CopyRaw, PlainLine, plainDo, plainWhat, usePlain, usePlainMode } from "@/components/novice/PlainError";
import { Button } from "@/components/ui/button";
import { TbHide, TbText } from "@/components/ui/toolbar";
import { SHORTCUT_LABELS } from "@/lib/commands";
import { shownCode } from "@/lib/plain/classify";
import type { DbError } from "@/lib/types";
import { cn, formatCount } from "@/lib/utils";

import { Banner, DismissButton } from "./TxControls";
import { tr } from "@/i18n";

interface Props {
  busy: boolean;
  saving: boolean;
  count: number;
  canUndo: boolean;
  canRedo: boolean;
  manual: boolean;
  onUndo: () => void;
  onRedo: () => void;
  onPreview: () => void;
  onDiscard: () => void;
  onSave: () => void;
  /** MongoDB: commands instead of SQL, no transaction. */
  mongo?: boolean;
  /** 新手界面 (1.15.0): 保存 keeps its text however narrow the row (it wraps instead). */
  keepSave?: boolean;
  /** Why nothing can be changed now (read elsewhere): all but 放弃 are off. */
  blocked?: string | null;
}

export function EditActions({ busy, saving, count, canUndo, canRedo, manual, onUndo, onRedo, onPreview, onDiscard, onSave, mongo, keepSave, blocked }: Props) {
  return (
    <>
      <Button variant="ghost" size="icon-sm" blocked={blocked} disabled={busy || !canUndo} onClick={onUndo} title={tr("tabs.undo", { undo_edit: SHORTCUT_LABELS.undo_edit })}>
        <Undo2 />
      </Button>
      <Button variant="ghost" size="icon-sm" blocked={blocked} disabled={busy || !canRedo} onClick={onRedo} title={tr("tabs.redo", { redo_edit: SHORTCUT_LABELS.redo_edit })}>
        <Redo2 />
      </Button>
      <div className="mx-0.5 h-4 w-px bg-border" />
      <span
        className={cn(
          "px-1 text-xs whitespace-nowrap tabular-nums",
          count > 0 ? "font-medium text-warning" : "text-faint-foreground group-data-[tb2]/tb:hidden",
        )}
        title={count > 0 ? tr("tabs.changes", { count: formatCount(count) }) : undefined}
      >
        {count > 0 ? (
          <>
            {formatCount(count)}
            <TbHide step={2}>{tr("tabs.changesSuffix", { count })}</TbHide>
          </>
        ) : (
          tr("tabs.noChanges")
        )}
      </span>
      <Button
        variant="ghost"
        size="sm"
        blocked={blocked}
        disabled={busy || count === 0}
        onClick={onPreview}
        title={tr("tabs.listSavingRuns", { unit: mongo ? tr("tabs.commands") : tr("tabs.statements"), preview_edits: SHORTCUT_LABELS.preview_edits })}
      >
        <FileCode2 />
        <TbText>{mongo ? tr("tabs.previewCommands") : tr("palette.previewSQL")}</TbText>
      </Button>
      <Button variant="ghost" size="sm" disabled={busy || count === 0} onClick={onDiscard} title={tr("tabs.discardAllChangesUndone")}>
        <X />
        <TbText>{tr("tabs.discard")}</TbText>
      </Button>
      <Button
        size="sm"
        blocked={blocked}
        disabled={busy || count === 0}
        onClick={onSave}
        title={
          mongo
            ? tr("tabs.runUpdateOneInsertOneDeleteOneOne", { save_edits: SHORTCUT_LABELS.save_edits })
            : manual
              ? tr("tabs.runTransactionWithoutCommitting", { save_edits: SHORTCUT_LABELS.save_edits })
              : tr("tabs.saveCommitOneTransaction", { save_edits: SHORTCUT_LABELS.save_edits })
        }
        className={cn("min-w-[60px]", !keepSave && "group-data-[tb3]/tb:min-w-0")}
      >
        {saving ? <Loader2 className="animate-spin" /> : <Save />}
        <TbText step={3} keep={keepSave}>{tr("tabs.save")}</TbText>
      </Button>
    </>
  );
}

/** A save that failed: everything was rolled back, the edits are still in the grid. */
export function SaveErrorBanner({
  err,
  onLocate,
  onDismiss,
}: {
  err: (DbError & { row?: string | null; inTx: boolean }) | null;
  onLocate?: () => void;
  onDismiss: () => void;
}) {
  // 大白话 (1.15.0): simple mode says what it means first, the original under 详细信息.
  const plain = usePlain(err);
  const plainMode = usePlainMode();
  const [open, setOpen] = useState(false);
  const rawId = useId();
  if (!err) return null;
  const where = err.row ?? null;
  const lead = !!plain && plainMode === "lead";
  const raw = (
    <>
      <span className="selectable">
        {shownCode(err.code) ? `[${err.code}] ` : ""}
        {err.message}
      </span>
      {err.detail && <span className="selectable text-muted-foreground"> {err.detail}</span>}
      {err.hint && <span className="selectable text-muted-foreground"> {err.hint}</span>}
      {err.position !== undefined && err.position !== null && <span className="text-muted-foreground"> {tr("plain.position", { n: err.position })}</span>}
    </>
  );
  return (
    <Banner tone="error" icon={<AlertTriangle />}>
      <span className="min-w-0 py-0.5 leading-relaxed">
        <b className="font-semibold">{tr("tabs.couldntSave")}</b>
        {tr("tabs.editsStillGrid", { outcome: err.inTx
          ? tr("tabs.statementsSaveWereAllUndone")
          : tr("tabs.wholeBatchWasRolledBack") })}<br />
        {where && <span className="font-medium">{tr("tabs.whereLabel", { where })}</span>}
        {lead && plain ? (
          <>
            <span data-testid="plain-banner">
              {plainWhat(plain.id)} <span className="text-muted-foreground">{tr("plain.whatToDo")}{plainDo(plain.id)}</span>
            </span>{" "}
            <button className="text-primary hover:underline" aria-expanded={open} aria-controls={rawId} onClick={() => setOpen(!open)}>
              {open ? tr("plain.hideDetails") : tr("plain.details")}
            </button>
            {/* Collapsed, the original stays readable for screen readers (visually hidden). */}
            <span id={rawId} data-testid="plain-banner-raw" className={open ? "mt-1 block" : "sr-only"}>
              {raw}
            </span>
            <span className="mt-1 block">
              <CopyRaw error={err} />
            </span>
          </>
        ) : (
          raw
        )}
        {plain && plainMode === "line" && <PlainLine plain={plain} className="mt-1" />}
      </span>
      {onLocate && (
        <Button size="sm" variant="secondary" className="ml-auto shrink-0" onClick={onLocate} title={tr("tabs.scrollRowFailed")}>
          <Crosshair />
          {tr("tabs.show")}</Button>
      )}
      <DismissButton onClick={onDismiss} />
    </Banner>
  );
}
