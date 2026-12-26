// 结果对比: two query results (any tabs, any connections) compared by key columns or as whole
// rows; the differing rows in the data comparison's grid. Loaded on first use.
import { ArrowLeftRight, Diff, Loader2 } from "lucide-react";
import { useEffect, useMemo, useState } from "react";

import { DiffGrid } from "@/components/grid/DiffGrid";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { DIFFERENT, ONLY_SOURCE, ONLY_TARGET, type RowKind, type RowOut } from "@/lib/dataDiff";
import { DiffCancelled, diffResults, matchColumns, type ResultDiff } from "@/lib/resultDiff";
import { cn, formatCount, formatMs } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { type ResultChoice, type ResultRef, refKey, resultChoices, useResultCompare } from "@/stores/resultCompare";
import { useTabs } from "@/stores/tabs";
import { tr } from "@/i18n";

export default function ResultCompareDialog() {
  const from = useResultCompare((s) => s.from);
  if (!from) return null;
  return <Compare key={refKey(from)} from={from} />;
}

const KINDS: { kind: RowKind; label: string; dot: string }[] = [
  { kind: DIFFERENT, get label() { return tr("compare.changed"); }, dot: "bg-amber-400" },
  { kind: ONLY_TARGET, get label() { return tr("compare.addedRightOnly"); }, dot: "bg-emerald-500" },
  { kind: ONLY_SOURCE, get label() { return tr("compare.deletedLeftOnly"); }, dot: "bg-red-500" },
];

function kindText(r: RowOut, side: "src" | "tgt"): string {
  if (r.kind === DIFFERENT) return side === "src" ? tr("compare.changedLeft") : tr("compare.changedRightPad");
  return r.kind === ONLY_SOURCE ? tr("compare.deleted") : tr("compare.added");
}

/** The key columns the result was edited by (one table, its key in the result), if any. */
function editKey(c: ResultChoice): string[] {
  if (c.ref.index === undefined) return [];
  const info = c.tab.resultEdits[c.ref.index]?.info;
  if (!info || info.sources.length !== 1 || info.sources[0].key.length === 0) return [];
  return info.sources[0].key.map((i) => c.result.columns[i]?.name).filter((n): n is string => !!n);
}

function Compare({ from }: { from: ResultRef }) {
  const close = useResultCompare((s) => s.close);
  const tabs = useTabs((s) => s.tabs);
  const configs = useConnections((s) => s.configs);
  // eslint-disable-next-line react-hooks/exhaustive-deps -- recomputed when tabs change
  const choices = useMemo(() => resultChoices(), [tabs]);
  const [left, setLeft] = useState(() => refKey(from));
  const [right, setRight] = useState(() => {
    const others = choices.filter((c) => c.key !== refKey(from));
    // Another result of the same tab first (pinned before the new run), then other tabs.
    return (others.find((c) => c.ref.tabId === from.tabId) ?? others[0])?.key ?? "";
  });
  const L = choices.find((c) => c.key === left) ?? null;
  const R = choices.find((c) => c.key === right) ?? null;
  const common = useMemo(
    () => (L && R ? matchColumns(L.result.columns, R.result.columns).pairs.map(([i]) => L.result.columns[i].name) : []),
    [L, R],
  );
  const [keys, setKeys] = useState<string[]>(() => {
    const c = choices.find((x) => x.key === refKey(from));
    return c ? editKey(c) : [];
  });
  const usedKeys = useMemo(() => keys.filter((k) => common.includes(k)), [keys, common]);
  const [state, setState] = useState<{ diff: ResultDiff | null; busy: boolean; error: string | null }>({
    diff: null,
    busy: false,
    error: null,
  });
  const [shown, setShown] = useState<Set<RowKind>>(() => new Set([DIFFERENT, ONLY_SOURCE, ONLY_TARGET]));

  const a = L?.result;
  const b = R?.result;
  useEffect(() => {
    if (!a || !b) return;
    let stop = false;
    setState((s) => ({ ...s, busy: true, error: null }));
    diffResults(a, b, usedKeys, { cancelled: () => stop }).then(
      (diff) => !stop && setState({ diff, busy: false, error: null }),
      (e) => !stop && !(e instanceof DiffCancelled) && setState({ diff: null, busy: false, error: String(e) }),
    );
    return () => {
      stop = true;
    };
  }, [a, b, usedKeys]);

  const diff = state.diff;
  const rows = useMemo(() => (diff ? diff.rows.filter((r) => shown.has(r.kind)) : []), [diff, shown]);
  const label = (c: ResultChoice) => {
    const conn = configs.find((x) => x.id === c.tab.connId)?.name ?? "";
    return tr("compare.rows", { conn, title: c.tab.title, label: c.label, rowsCount: `${formatCount(c.result.rows.length)}${c.result.hasMore ? "+" : ""}` });
  };
  const partial = [L && L.result.hasMore ? tr("compare.left") : null, R && R.result.hasMore ? tr("compare.right") : null].filter(Boolean);

  return (
    <Dialog open onOpenChange={(o) => !o && close()}>
      <DialogContent className="flex h-[86vh] w-[92vw] max-w-[1400px] flex-col gap-3 sm:max-w-[1400px]">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <Diff className="size-4 text-muted-foreground" />
            {tr("compare.compareResults")}</DialogTitle>
          <DialogDescription className="text-xs text-muted-foreground">
            {tr("compare.keyColumnsChosenRowsPaired")}</DialogDescription>
        </DialogHeader>
        <div className="grid grid-cols-[1fr_auto_1fr] items-center gap-2 text-xs">
          <ChoicePicker side={tr("compare.leftLabel")} value={left} choices={choices} label={label} onChange={setLeft} />
          <button
            className="flex size-7 items-center justify-center rounded-md text-muted-foreground hover:bg-hover hover:text-foreground"
            title={tr("compare.swapLeftRight")}
            onClick={() => {
              setLeft(right);
              setRight(left);
            }}
          >
            <ArrowLeftRight className="size-3.5" />
          </button>
          <ChoicePicker side={tr("compare.rightLabel")} value={right} choices={choices} label={label} onChange={setRight} />
        </div>
        {choices.length < 2 ? (
          <div className="flex flex-1 items-center justify-center text-xs text-muted-foreground">
            {tr("compare.theresOnlyOneResultPin")}</div>
        ) : (
          <>
            <div className="flex flex-wrap items-center gap-1.5 text-xs">
              <span className="text-muted-foreground">{tr("compare.keyColumns")}</span>
              {common.map((c) => {
                const on = usedKeys.includes(c);
                return (
                  <button
                    key={c}
                    onClick={() => setKeys(on ? keys.filter((k) => k !== c) : [...keys.filter((k) => common.includes(k)), c])}
                    className={cn(
                      "h-6 rounded-md border px-2 font-mono text-[11.5px]",
                      on ? "border-primary bg-primary/10 text-foreground" : "border-border text-muted-foreground hover:bg-hover",
                    )}
                  >
                    {c}
                  </button>
                );
              })}
              {common.length === 0 && <span className="text-destructive">{tr("compare.noColumnNamesCommon")}</span>}
              <span className="ml-1 text-faint-foreground">{usedKeys.length ? tr("compare.paired", { usedKeys: usedKeys.join(" + ") }) : tr("compare.wholeRowsCompared")}</span>
            </div>
            <div className="flex flex-wrap items-center gap-3 text-xs">
              {diff &&
                KINDS.map(({ kind, label: text, dot }) => {
                  const n = kind === DIFFERENT ? diff.counts.changed : kind === ONLY_SOURCE ? diff.counts.onlyA : diff.counts.onlyB;
                  if (kind === DIFFERENT && !diff.keys.length) return null;
                  return (
                    <label key={kind} className="flex cursor-default items-center gap-1.5">
                      <input
                        type="checkbox"
                        checked={shown.has(kind)}
                        onChange={(e) => {
                          const next = new Set(shown);
                          if (e.target.checked) next.add(kind);
                          else next.delete(kind);
                          setShown(next);
                        }}
                      />
                      <span className={cn("size-2 rounded-full", dot)} />
                      {text}
                      <span className="tabular-nums text-muted-foreground">{formatCount(n)}</span>
                    </label>
                  );
                })}
              {diff && <span className="text-muted-foreground">{tr("compare.same", { same: formatCount(diff.counts.same) })}</span>}
              {state.busy && (
                <span className="flex items-center gap-1 text-muted-foreground">
                  <Loader2 className="size-3 animate-spin" />
                  {tr("compare.comparing")}</span>
              )}
              {diff && !state.busy && <span className="ml-auto text-faint-foreground">{tr("compare.took", { elapsedMs: formatMs(diff.elapsedMs) })}</span>}
            </div>
            {diff && (diff.onlyA.length > 0 || diff.onlyB.length > 0 || diff.duplicateKeys > 0 || partial.length > 0) && (
              <div className="space-y-0.5 text-[11.5px] text-muted-foreground">
                {diff.onlyA.length > 0 && <div>{tr("compare.columnsOnlyLeftNotCompared", { onlyA: diff.onlyA.join(tr("common.listSep")) })}</div>}
                {diff.onlyB.length > 0 && <div>{tr("compare.columnsOnlyRightNotCompared", { onlyB: diff.onlyB.join(tr("common.listSep")) })}</div>}
                {diff.duplicateKeys > 0 && <div>{tr("compare.keyValuesRepeatRightPaired", { duplicateKeys: formatCount(diff.duplicateKeys) })}</div>}
                {partial.length > 0 && <div>{tr("compare.loadedOnlyPartRowsOnly", { partial: partial.join(tr("common.and")) })}</div>}
              </div>
            )}
            <div className="relative min-h-0 flex-1 overflow-hidden rounded-md border border-border">
              {state.error ? (
                <div className="p-4 text-xs text-destructive">{state.error}</div>
              ) : diff && rows.length === 0 && !state.busy ? (
                <div className="flex h-full items-center justify-center text-xs text-muted-foreground">
                  {diff.rows.length === 0 ? tr("compare.bothResultsSame") : tr("compare.noTypesChecked")}
                </div>
              ) : diff ? (
                <DiffGrid columns={diff.columns} rows={rows} kindText={kindText} sourceTint="delete" />
              ) : null}
            </div>
          </>
        )}
      </DialogContent>
    </Dialog>
  );
}

function ChoicePicker({
  side,
  value,
  choices,
  label,
  onChange,
}: {
  side: string;
  value: string;
  choices: ResultChoice[];
  label: (c: ResultChoice) => string;
  onChange: (key: string) => void;
}) {
  return (
    <label className="flex min-w-0 items-center gap-2">
      <span className="shrink-0 text-muted-foreground">{side}</span>
      <select
        value={value}
        onChange={(e) => onChange(e.target.value)}
        className="h-7 min-w-0 flex-1 truncate rounded-md border border-border bg-transparent px-1.5 text-xs text-foreground hover:bg-hover"
      >
        {!choices.some((c) => c.key === value) && <option value={value}>{tr("compare.closed")}</option>}
        {choices.map((c) => (
          <option key={c.key} value={c.key}>
            {label(c)}
          </option>
        ))}
      </select>
    </label>
  );
}
