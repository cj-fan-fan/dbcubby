// The restore preview of one backup (1.12.0): per table, the row counts then and now, how it
// is restored, what is kept / created again / lost, the rows added since (kept by default),
// the lock; then the confirmation (typed database name on production or another place),
// restore, and "Undo Restore". Every option asks the backend again: it decides, the view shows.
import { AlertTriangle, ArchiveRestore, Check, Info, Lock, ShieldCheck, Square } from "lucide-react";
import { useEffect, useMemo, useState, type ReactNode } from "react";

import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { ProdBadge } from "@/components/ui/toolbar";
import { Input } from "@/components/ui/input";
import { tr, trx } from "@/i18n";
import { toDbError } from "@/lib/api";
import {
  atomicNote,
  dotJoin,
  backupApi,
  cascadeRowText,
  columnNotes,
  columnsChanged,
  type Entry,
  entryContent,
  noticeText,
  type Item,
  locksTables,
  namesText,
  notifyBackupsChanged,
  losesNew,
  type Outcome,
  type Preview,
  rowsLost,
  restoreErrorText,
  sourceText,
  tablesCleared,
  tablesDropped,
  tablesLinked,
  tablesLosing,
  type TablePreview,
} from "@/lib/backup";
import { cn, formatCount, formatDuration, formatTime } from "@/lib/utils";

import { hasLost, LostLines, RestoreDone } from "./BackupTabView";
import { useConnections } from "@/stores/connections";

/** After an undo: what of each table wasn't put back, and where the values to put back still are:
 *  the "before restore" backup it was undoing, made at `from`, named to the second (a restore
 *  tried again makes another the same minute). The undo made one of its own (of what it found,
 *  `beforeCreatedMs`); when both were made the same second, the earlier. */
export function UndoLost({ outcome, from }: { outcome: Outcome; from: number }) {
  const time = formatTime(from, true);
  const same = outcome.beforeCreatedMs != null && formatTime(outcome.beforeCreatedMs, true) === time;
  const next = tr(same ? "backup.lostKeysNextUndoSameTime" : "backup.lostKeysNextUndo", { time });
  return (
    <>
      {outcome.tables
        .filter((t) => t.lost.length > 0 || (t.lostKeyCount ?? (t.lostKeys ?? []).length) > 0)
        .map((t) => (
          <div key={t.id} className="text-foreground/80">
            {t.id}
            <LostLines t={t} next={next} />
          </div>
        ))}
    </>
  );
}

export function itemText(i: Item): string {
  switch (i.kind) {
    case "grant":
      return tr("backup.itemGrant", { name: i.name });
    case "rls":
      return tr("backup.itemRls");
    case "policy":
      return tr("backup.itemPolicy", { name: i.name });
    case "trigger":
      return tr("backup.itemTrigger", { name: i.name });
    case "inboundFk":
      return tr("backup.itemInboundFk", { name: i.name });
    case "view":
      return tr("backup.itemView", { name: i.name });
    case "sequence":
      return tr("backup.itemSequence", { name: i.name });
    case "comment":
      return tr("backup.itemComment");
    case "publication":
      return tr("backup.itemPublication", { name: i.name });
    case "searchIndex":
      return tr("backup.itemSearchIndex", { name: i.name });
    default:
      return tr("backup.itemForeignKey", { name: i.name });
  }
}

/** The notes of a "Before running x.sql" entry: each table back to before the file first
 *  changed it; with rows-only tables, what that can't undo. */
export function sqlFileNotes(entry: Entry): string[] {
  if (entry.source.type !== "beforeChange" || entry.source.op !== "sqlFile") return [];
  const out = [tr("backup.sqlFileFirstChangeNote")];
  if (entry.tables.some((t) => t.partial)) out.push(tr("backup.sqlFileRowsNote"));
  return out;
}

/** What a restore does to the rows / documents the backup has, one line each. `deleteNew`: rows
 *  added since go (a whole table says how many on a line of its own). */
export function changeNotes(t: TablePreview, mongo: boolean, deleteNew = false): { text: string; tone?: "warn" | "muted" }[] {
  const docs = mongo && t.method === "merge";
  const out: { text: string; tone?: "warn" | "muted" }[] = [];
  const linked = t.linkedFrom ?? [];
  if (t.partial) out.push({ text: mongo ? tr(t.exists ? "backup.partialDocsNote" : "backup.partialDocsGoneNote", { count: t.backupRows }) : tr(linked.length > 0 ? "backup.partialNoteLinked" : "backup.partialNote") });
  if (linked.length > 0) out.push({ text: tr("backup.linkedFrom", { tables: namesText(linked) }), tone: "warn" });
  if (t.method === "drop") {
    out.push({ text: t.countedAll ? tr("backup.dropCounted", { count: formatCount(t.newRows ?? 0) }) : tr("backup.dropUncounted"), tone: "warn" });
  } else if (t.replacesAll) {
    if (!t.countedAll) out.push({ text: tr("backup.replacesUncounted"), tone: "warn" });
    else if (t.newRows) out.push({ text: tr("backup.replacesAll", { count: formatCount(t.newRows) }), tone: "warn" });
    else out.push({ text: tr("backup.replacesNone") });
  }
  if (t.keysBack) out.push({ text: tr("backup.keysBack", { count: formatCount(t.keysBack) }) });
  if (t.keysKept && !losesNew(t, deleteNew)) out.push({ text: tr("backup.keysKept", { count: formatCount(t.keysKept) }), tone: "warn" });
  if (t.missingRows) out.push({ text: tr(docs ? "backup.missingDocs" : "backup.missingRows", { count: formatCount(t.missingRows) }) });
  if (t.changedRows) out.push({ text: tr(docs ? "backup.changedDocs" : "backup.changedRows", { count: formatCount(t.changedRows) }), tone: "warn" });
  return out;
}

/** After an undo: what the restore had made, deleted (with where it can be had back) or left. */
export function madeNotes(out: Outcome): string[] {
  const dropped = out.tables.filter((t) => t.method === "drop");
  const notes = dropped.map((t) => tr("backup.undoneDropped", { table: t.id, count: formatCount(t.deleted) }));
  if (dropped.length > 0) notes.push(tr("backup.undoneDroppedSaved"));
  if (out.madeKept) return notes;
  return [...notes, ...out.tables.filter((t) => t.method === "leave").map((t) => t.why ?? tr("backup.undoneLeft", { table: t.id }))];
}

/** What an undo came to. "As before" only when nothing the restore brought is left. */
export function undoneText(out: Outcome | null, kept: number, docs: boolean): string {
  if (kept > 0) return tr(docs ? "backup.undoneKeptDocs" : "backup.undoneKept", { count: kept });
  return tr(out?.tables.some((t) => t.method === "leave") ? "backup.undoneMadeStays" : "backup.undone");
}

/** A label with how many it is about; nothing is counted in tables that stay whole. */
const newCount = (label: string, n: number) => (n > 0 ? `${label} (${formatCount(n)})` : label);

/** "rows in the backup → rows now", said in words (a bare "2 → 1" reads as what the restore does). */
export function rowsText(t: TablePreview): string {
  if (t.structureOnly) return tr("backup.contentStructure");
  if (t.method === "drop" || t.method === "leave") return "";
  const now = t.exists ? (t.currentRows == null ? "?" : t.currentExact ? formatCount(t.currentRows) : tr("backup.rowsNowAbout", { n: formatCount(t.currentRows) })) : "—";
  return tr("backup.rowsThenNow", { then: formatCount(t.backupRows), now });
}

/** The question before rows go for good, `null` when none do. `tables`: where they are.
 *  `dropped`: what an undo deletes whole, said first and counted on its own. */
export function lossQuestion(all: { rows: number; uncounted: string[] }, undo: boolean, docs: boolean, tables: string[], linked: string[] = [], cleared: string[] = [], columns: ReturnType<typeof columnsChanged> = { dropped: [], retyped: [] }, dropped: TablePreview[] = []): string | null {
  const parts: string[] = [];
  const whole = dropped.reduce((n, t) => n + (t.newRows ?? 0), 0);
  const lost = { rows: all.rows - whole, uncounted: all.uncounted.filter((id) => !dropped.some((t) => t.id === id)) };
  if (dropped.length > 0) parts.push(tr(dropped.every((t) => t.countedAll) ? "backup.undoDropConfirm" : "backup.undoDropUncountedConfirm", { tables: namesText(dropped.map((t) => t.id), 6), count: formatCount(whole) }));
  if (dropped.length > 0 && !docs) parts.push(tr("backup.undoDropLocks"));
  if (lost.rows > 0) parts.push(tr(undo ? (docs ? "backup.undoDeleteDocsConfirm" : "backup.undoDeleteConfirm") : docs ? "backup.restoreDeleteDocsConfirm" : "backup.restoreDeleteConfirm", { count: lost.rows, tables: namesText(tables, docs ? Infinity : 3) }));
  if (lost.uncounted.length > 0) parts.push(tr(undo ? "backup.undoUncountedConfirm" : "backup.restoreUncountedConfirm", { tables: lost.uncounted.join(tr("common.listSep")) }));
  if (linked.length > 0) parts.push(tr(undo ? "backup.undoLinkedConfirm" : "backup.linkedConfirm", { tables: namesText(linked, 6) }));
  if (cleared.length > 0) parts.push(tr("backup.clearedConfirm", { tables: namesText(cleared, 6) }));
  const changed = columnNotes(columns);
  if (changed.length > 0) parts.push(...changed, tr(undo ? "backup.undoBacksUp" : "backup.restoreBacksUp"));
  return parts.length > 0 ? parts.join("\n") : null;
}

/** The rows added since that "keep or delete" is about: `all` is the number the confirmation
 *  of deleting them says; `any`: a table it can be about (not one with only some rows backed up). Tables without a key lose theirs either way (`all` - `kept`). */
export function newRowsChoice(chosen: TablePreview[]): { any: boolean; all: number; kept: number; withoutKey: string[] } {
  const tables = chosen.filter((t) => t.partial === null && (t.newRows ?? 0) > 0 && t.method !== "drop");
  const sum = (list: TablePreview[]) => list.reduce((n, t) => n + (t.newRows ?? 0), 0);
  return { any: chosen.some((t) => t.partial === null && !t.replacesAll && t.method !== "leave"), all: sum(tables), kept: sum(tables.filter((t) => !t.replacesAll)), withoutKey: tables.filter((t) => t.replacesAll).map((t) => t.id) };
}

function WithoutKey({ choice }: { choice: ReturnType<typeof newRowsChoice> }) {
  if (choice.withoutKey.length === 0) return null;
  return <div className="w-full text-[11.5px] text-warning">{tr("backup.newRowsWithoutKey", { count: choice.all - choice.kept, tables: namesText(choice.withoutKey) })}</div>;
}

export function methodText(t: TablePreview, redis: boolean, mongo = false): string {
  switch (t.method) {
    case "merge":
      if (mongo) return tr("backup.methodMergeDocs");
      return redis ? tr("backup.methodMergeKeys") : tr("backup.methodMerge");
    case "alterMerge":
      return tr("backup.methodAlterMerge");
    case "rebuild":
      // MySQL swaps a table with triggers or of another engine even when nothing else differs.
      return t.swapReason ? tr("backup.methodSwap") : tr("backup.methodRebuild");
    case "create":
      return tr("backup.methodCreate");
    case "replace":
      return tr("backup.methodReplace");
    case "newTable":
      return tr("backup.methodNewTable", { name: t.newName ?? "" });
    case "structure":
      return tr("backup.methodStructure");
    case "drop":
      return tr("backup.methodDrop");
    case "leave":
      return tr("backup.methodLeave");
    default:
      return tr("backup.methodBlocked", { why: t.blocked ?? "" });
  }
}

export function PreviewPane({ entry, seconds = false, connId, focusTable, onError }: { entry: Entry; seconds?: boolean; connId: string; focusTable: string | null; onError: (m: string) => void }) {
  const [preview, setPreview] = useState<Preview | null>(null);
  const [loading, setLoading] = useState(true);
  const [tables, setTables] = useState<string[] | null>(focusTable ? [focusTable] : null);
  const [asNew, setAsNew] = useState(false);
  const [deleteNew, setDeleteNew] = useState(false);
  const [includeExpired, setIncludeExpired] = useState(false);
  const [typed, setTyped] = useState("");
  const [restoring, setRestoring] = useState(false);
  const [outcome, setOutcome] = useState<Outcome | null>(null);
  const [undoing, setUndoing] = useState(false);
  const [undone, setUndone] = useState(false);
  /** Rows the undo left there because they were chosen to stay. */
  const [undoKept, setUndoKept] = useState(0);
  /** Other tables whose rows went or changed with the undo. */
  const [undoLinked, setUndoLinked] = useState<string[]>([]);
  const [undoDone, setUndoDone] = useState<Outcome | null>(null);
  /** When the "before restore" backup being undone was made: named after an undo that couldn't
   *  put everything back. */
  const [undoFrom, setUndoFrom] = useState<number | null>(null);
  // Undo goes through a preview too: by default everything goes back to how it was,
  // rows that weren't there before the restore included (how many is shown and confirmed).
  const [undoPv, setUndoPv] = useState<Preview | null>(null);
  const [undoAsked, setUndoAsked] = useState(false);
  const [undoDeleteNew, setUndoDeleteNew] = useState(true);
  const [undoTyped, setUndoTyped] = useState("");
  const [error, setError] = useState<string | null>(null);
  /** Why the restore didn't happen: said next to the button (the top may be scrolled away). */
  const [restoreError, setRestoreError] = useState<string | null>(null);
  /** Goes up after a refused restore or undo: the preview is read again, so its numbers are today's. */
  const [attempt, setAttempt] = useState(0);

  const request = useMemo(
    () => ({ entryId: entry.id, backupConnId: entry.connId, connId, tables: tables ?? [], asNew, deleteNewRows: deleteNew, includeExpired }),
    [entry.id, entry.connId, connId, tables, asNew, deleteNew, includeExpired],
  );

  useEffect(() => {
    if (outcome) return;
    let live = true;
    setLoading(true);
    setError(null);
    backupApi.preview(request).then(
      (p) => {
        if (!live) return;
        setPreview(p);
        if (tables === null) setTables(p.tables.filter((t) => t.selected).map((t) => t.id));
        setLoading(false);
      },
      (e) => {
        if (!live) return;
        setError(toDbError(e).message);
        setLoading(false);
      },
    );
    return () => {
      live = false;
    };
    // `tables === null` only on the first load: the backend's default selection is taken.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [request, outcome, attempt]);
  useEffect(() => setRestoreError(null), [request]);

  const selected = new Set(tables ?? []);
  const chosen = preview?.tables.filter((t) => selected.has(t.id)) ?? [];
  const docs = entry.kind === "mongodb";
  const choice = newRowsChoice(chosen);
  const blocked = chosen.some((t) => t.method === "blocked");
  const needName = preview?.confirmName ?? null;
  const canRestore = !!preview && chosen.length > 0 && !blocked && !preview.refused && !restoring && !loading && (!needName || typed === needName);

  const toggle = async (t: TablePreview, on: boolean) => {
    if (on && t.managed) {
      const ok = await confirmAction({ title: tr("backup.preview"), message: tr("backup.managedWarning"), confirmLabel: tr("backup.restoreButton"), tone: "danger" });
      if (!ok) return;
    }
    setTables((cur) => {
      const s = new Set(cur ?? []);
      if (on) s.add(t.id);
      else s.delete(t.id);
      return [...s];
    });
  };

  const restore = async () => {
    if (!preview) return;
    const lost = rowsLost(preview, deleteNew);
    const ask = lossQuestion(lost, false, docs, tablesLosing(preview, deleteNew), tablesLinked(preview, deleteNew), tablesCleared(preview), columnsChanged(preview));
    if (ask && !(await confirmAction({ title: tr("backup.restoreButton"), message: ask, confirmLabel: tr("backup.restoreButton"), tone: "danger" }))) return;
    setRestoring(true);
    setRestoreError(null);
    try {
      const out = await backupApi.restore({ ...request, confirm: needName ? typed : null, confirmRows: lost.rows, confirmUncounted: lost.uncounted.length > 0 });
      setOutcome(out);
      notifyBackupsChanged();
      if (entry.kind === "redis") void useConnections.getState().redisChanged(connId);
    } catch (e) {
      setRestoreError(restoreErrorText(toDbError(e)));
      setAttempt((n) => n + 1);
    } finally {
      setRestoring(false);
    }
  };

  const beforeId = outcome?.beforeId ?? null;
  useEffect(() => {
    if (!undoAsked || !beforeId || undone) return;
    let live = true;
    backupApi.undoPreview(connId, beforeId, undoDeleteNew).then(
      (p) => live && setUndoPv(p),
      (e) => {
        if (!live) return;
        setUndoAsked(false);
        onError(toDbError(e).message);
      },
    );
    return () => {
      live = false;
    };
  }, [undoAsked, undoDeleteNew, beforeId, connId, undone, onError, attempt]);

  const undoChoice = newRowsChoice(undoPv?.tables.filter((t) => t.selected) ?? []);
  const undoName = undoPv?.confirmName ?? null;
  const undo = async () => {
    if (!beforeId || !undoPv) return;
    const lost = rowsLost(undoPv, undoDeleteNew);
    const ask = lossQuestion(lost, true, docs, tablesLosing(undoPv, undoDeleteNew), tablesLinked(undoPv, undoDeleteNew), tablesCleared(undoPv), columnsChanged(undoPv), tablesDropped(undoPv));
    if (ask && !(await confirmAction({ title: tr("backup.undoRestore"), message: ask, confirmLabel: tr("backup.undoRestore"), tone: "danger" }))) return;
    setUndoing(true);
    try {
      const out = await backupApi.undo(connId, beforeId, undoDeleteNew, undoName ? undoTyped : null, lost.rows, lost.uncounted.length > 0);
      setUndone(true);
      setUndoFrom(undoPv.entry.createdMs);
      setUndoKept(undoDeleteNew ? 0 : undoChoice.kept);
      setUndoLinked(out.linked ?? []);
      setUndoDone(out);
      setUndoPv(null);
      notifyBackupsChanged();
      if (entry.kind === "redis") void useConnections.getState().redisChanged(connId);
    } catch (e) {
      onError(restoreErrorText(toDbError(e), true));
      setAttempt((n) => n + 1);
    } finally {
      setUndoing(false);
    }
  };

  return (
    <div className="flex flex-col gap-3 px-4 py-3 text-[12.5px]">
      <div>
        <div className="flex items-center gap-2 text-[13px] font-medium">
          <ArchiveRestore className="size-4 text-muted-foreground" />
          {tr("backup.preview")}
          {preview?.production && <ProdBadge />}
        </div>
        <div className="mt-0.5 text-muted-foreground">
          {dotJoin([formatTime(entry.createdMs, seconds), sourceText(entry), entryContent(entry)])}
        </div>
      </div>
      {/* The preview couldn't be read (the database not reachable, or not there yet): read it again
          from here, once that is put right; reading shows as usual and a good read clears it. */}
      {error && <Problem text={error} onRetry={() => setAttempt((n) => n + 1)} />}
      {outcome ? (
        <>
          <RestoreDone docs={docs} keys={entry.kind === "redis"} outcome={outcome} onUndo={undone || undoAsked ? null : () => setUndoAsked(true)} undoing={undoing} />
          {undoAsked && !undone && !undoPv && <div className="text-muted-foreground">{tr("backup.loadingPreview")}</div>}
          {undoPv && !undone && (
            <div className="flex flex-col gap-2 rounded-md border border-border px-2.5 py-2">
              <div className="font-medium">{tr(undoDeleteNew || undoChoice.kept === 0 ? "backup.undoPreview" : "backup.undoPreviewKeep")}</div>
              {undoPv.tables
                .filter((t) => t.selected)
                .map((t) => (
                  <TableCard key={t.id} t={t} checked onToggle={() => {}} deleteNew={undoDeleteNew} fixed redis={entry.kind === "redis"} mongo={entry.kind === "mongodb"} />
                ))}
              {(undoChoice.kept > 0 || !undoDeleteNew || !!undoPv.refused || tablesDropped(undoPv).length > 0) && (
                <fieldset className="flex flex-wrap items-center gap-3">
                  <legend className="mb-1 text-[11.5px] text-muted-foreground">
                    {newCount(tr(docs ? "backup.undoNewDocsLabel" : "backup.undoNewRowsLabel"), undoChoice.all + tablesDropped(undoPv).reduce((n, t) => n + (t.newRows ?? 0), 0))}
                  </legend>
                  <label className="flex items-center gap-1.5">
                    <input type="radio" className="accent-primary" checked={undoDeleteNew} onChange={() => setUndoDeleteNew(true)} />
                    {tr("backup.undoDeleteNew")}
                  </label>
                  <label className="flex items-center gap-1.5">
                    <input type="radio" className="accent-primary" checked={!undoDeleteNew} onChange={() => setUndoDeleteNew(false)} />
                    {tr("backup.undoKeepNew")}
                  </label>
                  <WithoutKey choice={undoChoice} />
                </fieldset>
              )}
              {undoPv.refused && <Problem text={undoPv.refused} />}
              {undoName && (
                <div className="flex flex-col gap-1.5">
                  <label className="text-xs text-muted-foreground">
                    {trx("common.confirm", { typeLabel: tr("backup.typeToConfirm"), typeToConfirm: <span className="selectable font-mono font-medium text-foreground">{undoName}</span> })}
                  </label>
                  <Input value={undoTyped} spellCheck={false} autoComplete="off" className="w-72 font-mono text-xs" onChange={(e) => setUndoTyped(e.target.value)} />
                </div>
              )}
              <div className="flex flex-wrap items-center gap-2">
                <Button variant="secondary" disabled={undoing} onClick={() => { setUndoAsked(false); setUndoPv(null); setUndoDeleteNew(true); }}>
                  {tr("tabs.cancel")}
                </Button>
                <Button variant={undoPv.production ? "destructive" : "default"} disabled={undoing || !!undoPv.refused || (!!undoName && undoTyped !== undoName)} onClick={() => void undo()}>
                  {undoing ? tr("backup.undoing") : tr("backup.undoRestore")}
                </Button>
                {undoing && <StopButton connId={connId} />}
              </div>
            </div>
          )}
          {undone && undoDone?.madeKept && <Problem text={undoDone.madeKept} />}
          {undone && !undoDone?.madeKept && (undoDone && hasLost(undoDone) ? (
            <div className="flex items-center gap-1.5 font-medium text-warning">
              <AlertTriangle className="size-3.5" />
              {tr("backup.undoneLost")}
            </div>
          ) : (
            <div className="flex items-center gap-1.5 text-success">
              <Check className="size-3.5" />
              {undoneText(undoDone, undoKept, docs)}
            </div>
          ))}
          {undone && undoDone && hasLost(undoDone) && undoFrom !== null && <UndoLost outcome={undoDone} from={undoFrom} />}
          {undone && undoDone && madeNotes(undoDone).map((n) => <div key={n} className="text-foreground/80">{n}</div>)}
          {undone && undoLinked.length > 0 && (
            <div className="text-warning">{tr("backup.linkedDone", { tables: namesText(undoLinked, 6) })}</div>
          )}
        </>
      ) : !preview ? (
        <div className="text-muted-foreground">{loading ? tr("backup.loadingPreview") : null}</div>
      ) : (
        <>
          {entry.kind !== "redis" && entry.kind !== "mongodb" && (
            <fieldset className="flex flex-col gap-1">
              <legend className="mb-1 text-[11.5px] text-muted-foreground">{tr("backup.restoreTo")}</legend>
              <label className="flex items-start gap-2">
                <input type="radio" className="mt-0.5 accent-primary" checked={!asNew} onChange={() => setAsNew(false)} />
                <span>
                  {tr("backup.overwrite")}
                  <span className="block text-[11.5px] text-muted-foreground">{entry.kind === "sqlite" ? tr("backup.overwriteHintSqlite") : tr("backup.overwriteHint")}</span>
                </span>
              </label>
              <label className="flex items-start gap-2">
                <input type="radio" className="mt-0.5 accent-primary" checked={asNew} onChange={() => setAsNew(true)} />
                <span>
                  {tr("backup.asNew")}
                  <span className="block text-[11.5px] text-muted-foreground">{tr("backup.asNewHint")}</span>
                </span>
              </label>
            </fieldset>
          )}
          <div className={cn("flex flex-col gap-2", loading && "opacity-60")}>
            {preview.tables.map((t) => (
              <TableCard key={t.id} t={t} checked={selected.has(t.id)} onToggle={(on) => void toggle(t, on)} deleteNew={deleteNew} redis={entry.kind === "redis"} mongo={entry.kind === "mongodb"} />
            ))}
          </div>
          {!asNew && (choice.kept > 0 || deleteNew && choice.any) && (
            <fieldset className="flex flex-wrap items-center gap-3">
              <legend className="mb-1 text-[11.5px] text-muted-foreground">{tr(docs ? "backup.newDocsLabel" : "backup.newRowsLabel")} ({formatCount(choice.all)})</legend>
              <label className="flex items-center gap-1.5">
                <input type="radio" className="accent-primary" checked={!deleteNew} onChange={() => setDeleteNew(false)} />
                {tr("backup.keepNew")}
              </label>
              <label className="flex items-center gap-1.5">
                <input type="radio" className="accent-primary" checked={deleteNew} onChange={() => setDeleteNew(true)} />
                {tr("backup.deleteNew")}
              </label>
              <WithoutKey choice={choice} />
            </fieldset>
          )}
          {chosen.some((t) => (t.expired ?? 0) > 0) && (
            <label className="flex items-center gap-2">
              <input type="checkbox" className="size-3.5 accent-primary" checked={includeExpired} onChange={(e) => setIncludeExpired(e.target.checked)} />
              {tr("backup.includeExpired")}
            </label>
          )}
          <div className="flex flex-col gap-1 rounded-md border border-border bg-muted/50 px-2.5 py-2 text-[12px]">
            <div className="flex items-start gap-1.5">
              <ShieldCheck className="mt-0.5 size-3.5 shrink-0 text-muted-foreground" />
              {atomicNote(entry.kind, preview.atomic, entry.kind === "mongodb" && preview.tables.some((t) => t.method === "merge"))}
            </div>
            {chosen.length > 0 && locksTables(entry.kind) && (
              <div className={cn("flex items-start gap-1.5", preview.production && "text-warning")}>
                <Lock className="mt-0.5 size-3.5 shrink-0" />
                {(preview.production ? tr("backup.lockNoteProd", { time: formatDuration(Math.max(1, preview.lockSecs) * 1000) }) : tr("backup.lockNote", { time: formatDuration(Math.max(1, preview.lockSecs) * 1000) }))}
              </div>
            )}
            <div className="flex items-start gap-1.5">
              <Info className="mt-0.5 size-3.5 shrink-0 text-muted-foreground" />
              {tr("backup.beforeRestoreNote")}
            </div>
            {sqlFileNotes(entry).map((note) => (
              <div key={note} className="flex items-start gap-1.5">
                <Info className="mt-0.5 size-3.5 shrink-0 text-muted-foreground" />
                {note}
              </div>
            ))}
            {entry.kind !== "redis" && entry.kind !== "mongodb" && (
              <div className="flex items-start gap-1.5">
                <ShieldCheck className="mt-0.5 size-3.5 shrink-0 text-muted-foreground" />
                {tr("backup.verifyNote")}
              </div>
            )}
            {preview.otherPlace && (
              <div className="flex items-start gap-1.5 text-warning">
                <AlertTriangle className="mt-0.5 size-3.5 shrink-0" />
                {tr("backup.otherPlaceWarning", { from: preview.otherPlace.from, to: preview.otherPlace.to })}
              </div>
            )}
          </div>
          {needName && (
            <form
              className="flex flex-col gap-1.5"
              onSubmit={(e) => {
                e.preventDefault();
                if (canRestore) void restore();
              }}
            >
              <label className="text-xs text-muted-foreground">
                {trx("common.confirm", { typeLabel: tr("backup.typeToConfirm"), typeToConfirm: <span className="selectable font-mono font-medium text-foreground">{needName}</span> })}
              </label>
              <Input value={typed} spellCheck={false} autoComplete="off" className="w-72 font-mono text-xs" onChange={(e) => setTyped(e.target.value)} />
            </form>
          )}
          <RestoreBar problem={restoreError ?? preview.refused ?? null}>
            <Button variant={preview.production ? "destructive" : "default"} disabled={!canRestore} onClick={() => void restore()}>
              <ArchiveRestore />
              {restoring ? tr("backup.restoring") : tr("backup.restoreButton")}
            </Button>
            {restoring && <StopButton connId={connId} />}
            {chosen.length === 0 && <span className="text-muted-foreground">{tr("backup.nothingSelected")}</span>}
          </RestoreBar>
        </>
      )}
    </div>
  );
}

/** Beside the button of a restore or undo that runs. What became of it is said by its result: it
 *  may be done before it sees this. */
export function StopButton({ connId }: { connId: string }) {
  const [asked, setAsked] = useState<"no" | "yes" | "late">("no");
  const stop = async () => {
    setAsked("yes");
    if (!(await backupApi.cancel(connId).catch(() => false))) setAsked("late");
  };
  return (
    <>
      <Button variant="secondary" disabled={asked === "yes"} onClick={() => void stop()}>
        <Square />
        {asked === "yes" ? tr("backup.stopping") : tr("backup.cancelSnapshot")}
      </Button>
      {asked === "late" && <span className="text-muted-foreground">{tr("backup.stopTooLate")}</span>}
    </>
  );
}

/** The restore button with what went wrong: always in sight at the bottom, however low the window. */
export function RestoreBar({ problem, children }: { problem: string | null; children: ReactNode }) {
  return (
    <div className="sticky bottom-0 -mx-4 -mb-3 flex flex-col gap-2 border-t border-border bg-background px-4 py-2.5">
      {problem && <div className="max-h-28 overflow-y-auto"><Problem text={problem} /></div>}
      <div className="flex flex-wrap items-center gap-2">{children}</div>
    </div>
  );
}

/** An error in red; with `onRetry`, a "Try Again" button after it. */
export function Problem({ text, onRetry }: { text: string; onRetry?: () => void }) {
  return (
    <div role="alert" className="selectable flex items-start gap-1.5 rounded-md border border-destructive/40 bg-destructive/10 px-2.5 py-1.5 text-destructive">
      <AlertTriangle className="mt-0.5 size-3.5 shrink-0" />
      <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">{text}</span>
      {onRetry && (
        <Button size="sm" variant="secondary" className="-my-0.5 shrink-0" data-testid="preview-retry" onClick={onRetry}>
          {tr("backup.retry")}
        </Button>
      )}
    </div>
  );
}

export function TableCard({ t, checked, onToggle, deleteNew, fixed, redis = false, mongo = false }: { t: TablePreview; checked: boolean; onToggle: (on: boolean) => void; deleteNew: boolean; fixed?: boolean; redis?: boolean; mongo?: boolean }) {
  const notes: { text: string; tone?: "warn" | "muted" }[] = [];
  const further = t.cascadeFurther ?? [];
  const cleared = t.cascadeCleared ?? [];
  // What happens to other tables' rows, and (a swapped table) what doesn't: sentences of their own.
  const alone = t.cascade.filter((c) => c.action === "dangling" || c.action === "stops");
  const along = t.cascade.filter((c) => !alone.includes(c));
  if (!t.exists) notes.push({ text: tr("backup.notThereNow"), tone: "muted" });
  notes.push(...changeNotes(t, mongo, deleteNew));
  if (t.newRows && t.partial === null && !t.replacesAll) notes.push({ text: tr(deleteNew ? (mongo ? "backup.newDocsDeleted" : "backup.newRowsDeleted") : mongo ? "backup.newDocsKept" : "backup.newRowsKept", { count: formatCount(t.newRows) }), tone: deleteNew ? "warn" : undefined });
  if (t.exists && t.compareTried && !t.countedAll && !t.structureOnly && !t.replacesAll) notes.push({ text: tr("backup.notCountedAll"), tone: "muted" });
  if (t.triggersFire.length > 0) notes.push({ text: tr("backup.triggersFire", { names: t.triggersFire.join(tr("common.listSep")) }), tone: "warn" });
  if (t.swapReason === "triggers") notes.push({ text: tr("backup.swapTriggers"), tone: "warn" });
  if (t.swapReason === "engine") notes.push({ text: tr("backup.swapEngine"), tone: "warn" });
  if (t.managed) notes.push({ text: tr("backup.managedSchema"), tone: "warn" });
  if ((t.expired ?? 0) > 0) notes.push({ text: tr("backup.expiredKeys", { count: t.expired ?? 0 }), tone: "muted" });
  return (
    <label className={cn("flex gap-2 rounded-md border px-2.5 py-2", checked ? "border-primary/50 bg-primary/5" : "border-border")}>
      {!fixed && <input type="checkbox" className="mt-0.5 size-3.5 shrink-0 accent-primary" checked={checked} onChange={(e) => onToggle(e.target.checked)} />}
      <div className="flex min-w-0 flex-1 flex-col gap-1">
        <div className="flex items-baseline justify-between gap-3">
          <span className="truncate font-mono text-[12px] font-medium">{t.id}</span>
          <span className="shrink-0 text-[11.5px] text-muted-foreground tabular-nums">{rowsText(t)}</span>
        </div>
        <div className={cn("text-[12px]", t.method === "blocked" ? "text-destructive" : "text-foreground/80")}>{methodText(t, redis, mongo)}</div>
        {notes.map((n, i) => (
          <div key={i} className={cn("text-[11.5px]", n.tone === "warn" ? "text-warning" : n.tone === "muted" ? "text-muted-foreground" : "text-foreground/80")}>
            {n.text}
          </div>
        ))}
        {t.changes.length > 0 && (
          <div className="text-[11.5px]">
            <div className="text-muted-foreground">{tr("backup.structureChanges")}</div>
            <ul className="ml-4 list-disc">
              {t.changes.map((c, i) => (
                <li key={i}>{c}</li>
              ))}
            </ul>
          </div>
        )}
        {(t.notices ?? []).map((n) => (
          <div key={n.code} className="text-[11.5px] text-warning">
            {noticeText(n)}
          </div>
        ))}
        {columnNotes({ dropped: t.droppedColumns, retyped: t.retypedColumns }).map((n) => (
          <div key={n} className="text-[11.5px] text-warning">
            {n}
          </div>
        ))}
        {losesNew(t, deleteNew) && along.length > 0 && (
          <div className="text-[11.5px] text-warning">{tr(t.replacesAll ? "backup.cascadeTitleWhole" : "backup.cascadeTitle", { items: along.map(cascadeRowText).join(tr("common.listSep")) })}</div>
        )}
        {losesNew(t, deleteNew) &&
          alone.map((c, i) => (
            <div key={i} className="text-[11.5px] text-warning">
              {cascadeRowText(c)}
            </div>
          ))}
        {losesNew(t, deleteNew) && further.length > 0 && <div className="text-[11.5px] text-warning">{tr("backup.cascadeFurther", { tables: namesText(further, 6) })}</div>}
        {cleared.length > 0 && <div className="text-[11.5px] text-warning">{tr("backup.cascadeCleared", { tables: namesText(cleared, 6) })}</div>}
        {(t.linkedTriggers ?? []).length > 0 && <div className="text-[11.5px] text-warning">{tr("backup.linkedTriggers", { tables: namesText(t.linkedTriggers ?? [], 6) })}</div>}
        <Items title={tr("backup.keepTitle")} items={t.keep} />
        <Items title={tr("backup.rebuildTitle")} items={t.rebuild} />
        <Items title={tr("backup.lostTitle")} items={t.lost} tone="warn" />
      </div>
    </label>
  );
}

export function Items({ title, items, tone }: { title: string; items: Item[]; tone?: "warn" }) {
  if (items.length === 0) return null;
  return (
    <div className={cn("text-[11.5px]", tone === "warn" ? "text-warning" : "text-muted-foreground")}>
      {tr("backup.itemsLine", { title, items: items.map((i) => (tone === "warn" && i.kind === "searchIndex" ? tr("backup.itemSearchIndexStale", { name: i.name }) : itemText(i))).join(tr("common.listSep")) })}
    </div>
  );
}
