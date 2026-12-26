// Virtual relations in the ER diagram: the dialog that adds or edits one, the panel listing
// them with the suggestions guessed from column names, and the note editor of the selected one.
// They live in the app's data only (src-tauri/src/store/virtual_relations.rs).
import { ArrowLeftRight, Check, Lightbulb, Plus, Spline, Trash2, X } from "lucide-react";
import { useEffect, useMemo, useState } from "react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import {
  cardinality,
  cardinalityText,
  type ErModel,
  type ErTableKey,
  NOTE_MAX,
  type Relation,
  signature,
  tableId,
  type VirtualRelation,
} from "@/lib/er";
import { cn } from "@/lib/utils";
import { tr, trx } from "@/i18n";

const selectCls = "h-7 min-w-0 rounded-md border border-input-border bg-input px-1.5 text-[12.5px] outline-none focus:border-primary";

/** Adds (empty id) or edits a virtual relation. */
export function VirtualDialog({
  model,
  initial,
  label,
  onSave,
  onDelete,
  onClose,
}: {
  model: ErModel;
  initial: VirtualRelation;
  label: (k: ErTableKey) => string;
  onSave: (r: VirtualRelation) => Promise<string | null>;
  onDelete: (id: string) => void;
  onClose: () => void;
}) {
  const tables = useMemo(() => [...model.tables].sort((a, b) => label(a).localeCompare(label(b))), [model, label]);
  const [from, setFrom] = useState(tableId(initial.from));
  // A new relation from a menu has no referenced table yet.
  const [to, setTo] = useState(initial.to.name ? tableId(initial.to) : "");
  const [pairs, setPairs] = useState<[string, string][]>(() =>
    initial.fromColumns.length ? initial.fromColumns.map((c, i) => [c, initial.toColumns[i] ?? ""]) : [["", ""]],
  );
  const [note, setNote] = useState(initial.note);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const fromT = tables.find((t) => tableId(t) === from);
  const toT = tables.find((t) => tableId(t) === to);

  // A referenced table picked: its one-column primary key is the natural target.
  const pickTo = (id: string) => {
    setTo(id);
    const t = tables.find((x) => tableId(x) === id);
    const pk = t?.primaryKey.length === 1 ? t.primaryKey[0] : "";
    setPairs((p) => p.map(([f, c], i) => [f, i === 0 && (!c || !t?.columns.some((x) => x.name === c)) ? pk : c]));
  };
  const swap = () => {
    setFrom(to);
    setTo(from);
    setPairs((p) => p.map(([a, b]) => [b, a]));
  };
  const link = fromT && toT ? { from: { schema: fromT.schema, name: fromT.name }, fromColumns: pairs.map((p) => p[0]), to: { schema: toT.schema, name: toT.name }, toColumns: pairs.map((p) => p[1]) } : null;
  const complete = !!link && pairs.every(([a, b]) => a && b);
  const selfSame = complete && from === to && pairs.every(([a, b]) => a === b);
  const typeWarn =
    complete && fromT && toT
      ? pairs
          .map(([a, b]) => [fromT.columns.find((c) => c.name === a), toT.columns.find((c) => c.name === b)] as const)
          .filter(([a, b]) => a && b && family(a.dataType) !== family(b.dataType))
          .map(([a, b]) => tr("er.haveDifferentTypes", { name: a!.name, dataType: a!.dataType, name2: b!.name, dataType2: b!.dataType }))
      : [];

  const submit = async () => {
    if (!link || !complete || selfSame || busy) return;
    setBusy(true);
    setError(null);
    const err = await onSave({ ...initial, ...link, note: note.trim() });
    setBusy(false);
    if (err) setError(err);
    else onClose();
  };

  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="max-w-[560px]" onOpenAutoFocus={(e) => e.preventDefault()}>
        <DialogHeader>
          <DialogTitle>{initial.id ? tr("er.editVirtual") : tr("er.addVirtualRelationTitle")}</DialogTitle>
          <DialogDescription>{tr("er.savedOnlyAppsDataMac")}</DialogDescription>
        </DialogHeader>
        <div className="flex flex-col gap-3 px-5 pb-4 text-[13px]">
          <div className="grid items-center gap-x-2 gap-y-1.5" style={{ gridTemplateColumns: "1fr 28px 1fr" }}>
            <span className="text-xs text-muted-foreground">{tr("er.referencingManySide")}</span>
            <span />
            <span className="text-xs text-muted-foreground">{tr("er.referencedOneSide")}</span>
            <select aria-label={tr("er.referencingTable")} className={selectCls} value={from} onChange={(e) => setFrom(e.target.value)}>
              {tables.map((t) => (
                <option key={tableId(t)} value={tableId(t)}>
                  {label(t)}
                </option>
              ))}
            </select>
            <Button variant="ghost" size="icon-sm" title={tr("er.swapDirection")} onClick={swap}>
              <ArrowLeftRight />
            </Button>
            <select aria-label={tr("er.referencedTable")} className={selectCls} value={to} onChange={(e) => pickTo(e.target.value)}>
              {!to && (
                <option value="" disabled>
                  {tr("er.chooseTable")}</option>
              )}
              {tables.map((t) => (
                <option key={tableId(t)} value={tableId(t)}>
                  {label(t)}
                </option>
              ))}
            </select>
            {pairs.map(([a, b], i) => (
              <PairRow
                key={i}
                a={a}
                b={b}
                fromCols={fromT?.columns.map((c) => c.name) ?? []}
                toCols={toT?.columns.map((c) => c.name) ?? []}
                onChange={(na, nb) => setPairs((p) => p.map((x, j) => (j === i ? [na, nb] : x)))}
                onRemove={pairs.length > 1 ? () => setPairs((p) => p.filter((_, j) => j !== i)) : null}
              />
            ))}
          </div>
          <button type="button" className="flex w-fit items-center gap-1 text-xs text-primary hover:underline" onClick={() => setPairs((p) => [...p, ["", ""]])}>
            <Plus className="size-3" /> {tr("er.addAnotherColumnPairComposite")}</button>
          {complete && !selfSame && <div className="text-xs text-muted-foreground">{cardinalityText(cardinality(model, link!))}</div>}
          {selfSame && <div className="text-xs text-destructive">{tr("er.columnCantReferenceItself")}</div>}
          {typeWarn.map((w) => (
            <div key={w} className="text-xs text-warning">
              {tr("er.sureTheyCorrespond", { w })}</div>
          ))}
          <label className="flex flex-col gap-1">
            <span className="text-xs text-muted-foreground">{tr("er.noteOptionalOneSentence")}</span>
            <input
              className="h-7 rounded-md border border-input-border bg-input px-2 text-[13px] outline-none focus:border-primary"
              value={note}
              maxLength={NOTE_MAX}
              placeholder={tr("er.eGOldSystemHas")}
              onChange={(e) => setNote(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && !e.nativeEvent.isComposing && void submit()}
            />
          </label>
          {error && <span className="selectable text-xs text-destructive">{error}</span>}
        </div>
        <DialogFooter>
          {initial.id && (
            <Button
              variant="ghost"
              className="mr-auto text-destructive"
              onClick={() => {
                onDelete(initial.id);
                onClose();
              }}
            >
              <Trash2 /> {tr("er.delete")}</Button>
          )}
          <Button variant="ghost" onClick={onClose}>
            {tr("tabs.cancel")}</Button>
          <Button onClick={() => void submit()} disabled={!complete || selfSame || busy}>
            {initial.id ? tr("tabs.save") : tr("common.add")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function PairRow({
  a,
  b,
  fromCols,
  toCols,
  onChange,
  onRemove,
}: {
  a: string;
  b: string;
  fromCols: string[];
  toCols: string[];
  onChange: (a: string, b: string) => void;
  onRemove: (() => void) | null;
}) {
  return (
    <>
      <select aria-label={tr("er.referencingColumn")} className={selectCls} value={a} onChange={(e) => onChange(e.target.value, b)}>
        <option value="">{tr("er.chooseColumn")}</option>
        {fromCols.map((c) => (
          <option key={c} value={c}>
            {c}
          </option>
        ))}
      </select>
      <span className="text-center text-muted-foreground">→</span>
      <div className="flex min-w-0 items-center gap-1">
        <select aria-label={tr("design.referencedColumn")} className={cn(selectCls, "flex-1")} value={b} onChange={(e) => onChange(a, e.target.value)}>
          <option value="">{tr("er.chooseColumn")}</option>
          {toCols.map((c) => (
            <option key={c} value={c}>
              {c}
            </option>
          ))}
        </select>
        {onRemove && (
          <button type="button" className="rounded p-0.5 text-muted-foreground hover:bg-hover" title={tr("design.removePair")} onClick={onRemove}>
            <X className="size-3.5" />
          </button>
        )}
      </div>
    </>
  );
}

/** Rough type family, for the "types differ" warning only. */
function family(t: string): string {
  const s = t.toLowerCase();
  if (/int|serial|bit\b/.test(s)) return "int";
  if (/dec|num|real|float|double|money/.test(s)) return "num";
  if (/uuid/.test(s)) return "uuid";
  if (/char|text|clob|string|enum/.test(s)) return "text";
  if (/date|time/.test(s)) return "time";
  if (/bin|blob|byte/.test(s)) return "bin";
  return s || "any";
}

/** The list of virtual relations and the open suggestions (⌘L). */
export function VirtualPanel({
  virtual,
  stale,
  suggested,
  dismissedCount,
  label,
  onSelect,
  onPreview,
  onConfirm,
  onConfirmAll,
  onDismiss,
  onRestoreDismissed,
  onEdit,
  onDelete,
  onAdd,
  onClose,
}: {
  virtual: Relation[];
  stale: { rel: VirtualRelation; reason: string }[];
  suggested: Relation[];
  dismissedCount: number;
  label: (k: ErTableKey) => string;
  onSelect: (id: string) => void;
  onPreview: (r: Relation | null) => void;
  onConfirm: (r: Relation) => void;
  onConfirmAll: () => void;
  onDismiss: (r: Relation) => void;
  onRestoreDismissed: () => void;
  onEdit: (id: string) => void;
  onDelete: (id: string) => void;
  onAdd: () => void;
  onClose: () => void;
}) {
  const [tab, setTab] = useState<"suggested" | "added">(suggested.length > 0 || virtual.length === 0 ? "suggested" : "added");
  useEffect(() => () => onPreview(null), [onPreview]);
  const pair = (r: Pick<Relation, "from" | "fromColumns" | "to" | "toColumns">) =>
    `${label(r.from)}.${r.fromColumns.join(", ")} → ${label(r.to)}.${r.toColumns.join(", ")}`;
  return (
    <div
      data-ui
      className="absolute left-2 flex cursor-default flex-col rounded-lg border border-border bg-popover text-xs text-popover-foreground shadow-popover"
      style={{ top: 8, width: 400, maxHeight: "calc(100% - 64px)" }}
      onPointerDown={(e) => e.stopPropagation()}
      onContextMenu={(e) => e.stopPropagation()}
    >
      <div className="flex items-center gap-1.5 px-3 pt-2.5 pb-1.5">
        <Spline className="size-3.5 text-muted-foreground" />
        <span className="flex-1 text-[13px] font-semibold">{tr("er.virtualRelationsTitle")}</span>
        <Button variant="ghost" size="sm" onClick={onAdd} title={tr("er.addVirtualRelationHand")}>
          <Plus /> {tr("er.add")}</Button>
        <button className="rounded p-0.5 text-muted-foreground hover:bg-hover hover:text-foreground" title={tr("er.closeL")} onClick={onClose}>
          <X className="size-3.5" />
        </button>
      </div>
      <div role="tablist" className="mx-3 mb-1.5 flex h-6 items-center gap-px rounded-md bg-muted p-[2px]">
        {(
          [
            ["suggested", tr("er.suggestionsSuggestedcount", { suggestedCount: suggested.length })],
            ["added", tr("er.added", { relationsCount: virtual.length + stale.length })],
          ] as const
        ).map(([k, l]) => (
          <button
            key={k}
            role="tab"
            aria-selected={tab === k}
            onClick={() => setTab(k)}
            className={cn("flex h-[20px] flex-1 items-center justify-center rounded-[4px] text-xs text-muted-foreground", tab === k ? "bg-background text-foreground shadow-[0_0.5px_2px_rgba(0,0,0,0.15)]" : "hover:text-foreground")}
          >
            {l}
          </button>
        ))}
      </div>
      <div className="min-h-0 flex-1 overflow-auto px-1.5 pb-1.5">
        {tab === "suggested" ? (
          suggested.length === 0 ? (
            <Empty>
              {trx("er.noNewSuggestionsSuggestionsGuessed", { fromCol: <span className="font-mono">user_id</span>, toCol: <span className="font-mono">users.id</span> })}</Empty>
          ) : (
            <>
              <div className="flex items-center gap-1 px-1.5 pb-1 text-[11px] text-muted-foreground">
                <Lightbulb className="size-3" />
                <span className="flex-1">{tr("er.guessedColumnNamesTheyOnly")}</span>
                <button className="text-primary hover:underline" onClick={onConfirmAll}>
                  {tr("er.confirmAll")}</button>
              </div>
              {suggested.map((r) => (
                <div
                  key={r.id}
                  className="group flex items-center gap-1 rounded-md px-1.5 py-1 hover:bg-hover"
                  onMouseEnter={() => onPreview(r)}
                  onMouseLeave={() => onPreview(null)}
                >
                  <span className="min-w-0 flex-1 truncate font-mono text-[11px]" title={pair(r)}>
                    {pair(r)}
                  </span>
                  <Button variant="secondary" size="sm" className="h-5 px-1.5 text-[11px]" onClick={() => onConfirm(r)} title={tr("er.confirmVirtual")}>
                    <Check className="size-3" /> {tr("er.confirm")}</Button>
                  <button className="rounded p-0.5 text-muted-foreground hover:bg-active hover:text-foreground" title={tr("er.ignoreSuggestionTooltip")} onClick={() => onDismiss(r)}>
                    <X className="size-3.5" />
                  </button>
                </div>
              ))}
            </>
          )
        ) : virtual.length + stale.length === 0 ? (
          <Empty>{tr("er.noVirtualRelationsYetDiagram")}</Empty>
        ) : (
          <>
            {virtual.map((r) => (
              <div key={r.id} className="group flex items-start gap-1 rounded-md px-1.5 py-1 hover:bg-hover">
                <button className="min-w-0 flex-1 text-left" onClick={() => onSelect(r.id)} title={tr("er.selectDiagram")}>
                  <div className="truncate font-mono text-[11px]">{pair(r)}</div>
                  {r.note && <div className="truncate text-muted-foreground">{r.note}</div>}
                </button>
                <button className="rounded p-0.5 text-muted-foreground opacity-0 group-hover:opacity-100 hover:bg-active" title={tr("common.edit")} onClick={() => onEdit(r.id)}>
                  <Spline className="size-3.5" />
                </button>
                <button className="rounded p-0.5 text-muted-foreground opacity-0 group-hover:opacity-100 hover:bg-active hover:text-destructive" title={tr("users.deleteVerb")} onClick={() => onDelete(r.id)}>
                  <Trash2 className="size-3.5" />
                </button>
              </div>
            ))}
            {stale.map(({ rel, reason }) => (
              <div key={rel.id} className="flex items-start gap-1 rounded-md px-1.5 py-1 hover:bg-hover">
                <div className="min-w-0 flex-1">
                  <div className="truncate font-mono text-[11px] text-muted-foreground line-through">{pair(rel)}</div>
                  <div className="text-warning">{tr("er.notDrawn", { reason })}</div>
                </div>
                <button className="rounded p-0.5 text-muted-foreground hover:bg-active hover:text-destructive" title={tr("users.deleteVerb")} onClick={() => onDelete(rel.id)}>
                  <Trash2 className="size-3.5" />
                </button>
              </div>
            ))}
          </>
        )}
      </div>
      <div className="flex items-center border-t border-border px-3 py-1.5 text-[11px] text-faint-foreground">
        <span className="flex-1">{tr("er.storedOnlyMacNeverWritten")}</span>
        {dismissedCount > 0 && (
          <button className="text-primary hover:underline" onClick={onRestoreDismissed}>
            {tr("er.restoreIgnored", { dismissedCount })}</button>
        )}
      </div>
    </div>
  );
}

function Empty({ children }: { children: React.ReactNode }) {
  return <div className="px-2 py-4 text-center leading-relaxed text-muted-foreground">{children}</div>;
}

/** The note of the selected virtual relation, edited in place (saved on Enter or leaving). */
export function NoteEditor({ rel, onSave }: { rel: Relation; onSave: (note: string) => void }) {
  const [text, setText] = useState(rel.note ?? "");
  useEffect(() => setText(rel.note ?? ""), [rel.id, rel.note]);
  const commit = () => {
    if (text.trim() !== (rel.note ?? "")) onSave(text.trim());
  };
  return (
    <label className="mb-2 flex flex-col gap-1">
      <span className="text-muted-foreground">{tr("er.noteLabel")}</span>
      <textarea
        aria-label={tr("er.virtualRelationNote")}
        className="min-h-[46px] resize-none rounded-md border border-input-border bg-input px-2 py-1 text-xs outline-none focus:border-primary"
        value={text}
        maxLength={NOTE_MAX}
        placeholder={tr("er.writeNoteReturnSave")}
        onChange={(e) => setText(e.target.value)}
        onBlur={commit}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
            e.preventDefault();
            commit();
            (e.target as HTMLTextAreaElement).blur();
          } else if (e.key === "Escape") {
            setText(rel.note ?? "");
          }
          e.stopPropagation();
        }}
      />
    </label>
  );
}

/** Same link already drawn (declared, virtual or suggested). */
export function sameLink(a: Relation[], r: Pick<Relation, "from" | "fromColumns" | "to" | "toColumns">): Relation | undefined {
  const s = signature(r);
  return a.find((x) => signature(x) === s);
}
