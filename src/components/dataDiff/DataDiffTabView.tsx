// Data comparison tab: pick a source and a target (same kind: MySQL, PostgreSQL or SQLite),
// choose the tables (columns to ignore, a WHERE per table; tables and columns of other names
// paired by hand, key columns for tables without a key, else whole rows), compare, look at the
// differing rows of a table (source and target lines one under the other, differing cells
// highlighted), pick what to sync, then preview and run the script that makes the target's
// rows match the source's. Loaded the first time the tab opens.
import { useLocalDraft } from "@/lib/localDrafts";
import { listen } from "@tauri-apps/api/event";
import { writeText } from "@/lib/clipboard";
import {
  AlertTriangle,
  ArrowLeft,
  ArrowLeftRight,
  Check,
  ChevronLeft,
  ChevronRight,
  Copy,
  Diff,
  FileDown,
  Loader2,
  Play,
  RotateCcw,
  Search,
  Settings2,
  SquareTerminal,
  Unlink,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { DiffGrid as SharedDiffGrid, type DiffGridColumn } from "@/components/grid/DiffGrid";
import { Banner, SidePicker } from "@/components/schemaDiff/shared";
import { UNKNOWN_PLACE } from "@/lib/place";
import { useMoved } from "@/lib/useMoved";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Input } from "@/components/ui/input";
import { toDbError } from "@/lib/api";
import {
  buildOptions,
  columnChoices,
  dataApi,
  type DataDiffResult,
  diffCount,
  DIFFERENT,
  KIND_INFO,
  newRunId,
  ONLY_SOURCE,
  ONLY_TARGET,
  pairableTargets,
  pairColumn,
  type Pairing,
  type Pairings,
  pairingOptions,
  type PickOp,
  type Picked,
  pickedText,
  type Progress,
  restoreChoices,
  restorePairings,
  type RowKind,
  type RowOut,
  type RowsPage,
  type SavedPrefs,
  type ScriptInfo,
  setPairing,
  sortTables,
  type SyncOutcome,
  type TableChoice,
  type TableInfo,
  type TablePicks,
  type TableResult,
  toPrefs,
  totals,
} from "@/lib/dataDiff";
import { notifyHistory } from "@/lib/historyBus";
import { prefsKey, sameSide, type Side, sideLabel } from "@/lib/schemaDiff";
import type { DbError } from "@/lib/types";
import { cn, formatBytes, formatCount, formatMs } from "@/lib/utils";
import { saveDialog } from "@/lib/saveDialog";
import { useConnections } from "@/stores/connections";
import { type DataDiffTab, useTabs } from "@/stores/tabs";
import { tr, trx } from "@/i18n";

type Mode = "setup" | "overview" | "table" | "script" | "result";

interface Run {
  kind: "compare" | "sync";
  id: string;
  progress: Progress | null;
}

export default function DataDiffTabView({ tab, active }: { tab: DataDiffTab; active: boolean }) {
  const configs = useConnections((s) => s.configs);
  const connName = useCallback((id: string) => configs.find((c) => c.id === id)?.name ?? tr("dataDiff.deletedConnection"), [configs]);
  const patchTab = useTabs((s) => s.patchTab);

  const [source, setSource] = useState<Side | null>(null);
  const [target, setTarget] = useState<Side | null>(null);
  /** Tables to check alone when the list loads (the sidebar's table menu). */
  const onlyTables = useRef<string[] | null>(null);

  const [tables, setTables] = useState<TableInfo[] | null>(null);
  const [tablesFor, setTablesFor] = useState<string | null>(null);
  const [choices, setChoices] = useState<Record<string, TableChoice>>({});
  const [trimTrailing, setTrimTrailing] = useState(false);
  const [saved, setSaved] = useState<SavedPrefs | null>(null);
  /** Tables and columns paired by hand, key columns picked (per source table). */
  const [pairings, setPairings] = useState<Pairings>({});
  /** The pair whose remembered choices are loaded. */
  const [prefsFor, setPrefsFor] = useState<string | null>(null);
  const [query, setQuery] = useState("");
  const [open, setOpen] = useState<string | null>(null);

  const [result, setResult] = useState<DataDiffResult | null>(null);
  const [compared, setCompared] = useState<{ source: Side; target: Side } | null>(null);
  const [picks, setPicks] = useState<TablePicks[]>([]);
  const [detail, setDetail] = useState<string | null>(null);
  const [script, setScript] = useState<ScriptInfo | null>(null);
  const [sync, setSync] = useState<SyncOutcome | null>(null);
  const [mode, setMode] = useState<Mode>("setup");

  const [run, setRun] = useState<Run | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<DbError | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  // A comparison (running or done) lives here only: a language switch would drop it.
  useLocalDraft(!!run || !!result, tr("settings.draftTab", { title: tab.title }));

  // Pre-selection: the sidebar / 接着对比数据 set the sides; otherwise the pair used last.
  useEffect(() => {
    let cancelled = false;
    void (async () => {
      const last = await dataApi.prefsGet(null).catch(() => null);
      if (cancelled) return;
      const p = tab.preset;
      if (p?.source && (tab.presetForced || !last)) {
        setSource(p.source);
        setTarget(p.target ?? (last && sameSide(last.source, p.source) ? last.target : null));
        onlyTables.current = p.tables ?? null;
      } else if (last) {
        setSource(last.source);
        setTarget(last.target);
      }
      setMode("setup");
    })();
    return () => {
      cancelled = true;
    };
  }, [tab.presetNonce, tab.preset, tab.presetForced]);

  const kindOf = useCallback((x: Side | null) => configs.find((c) => c.id === x?.connId)?.kind, [configs]);
  const sourceKind = kindOf(source);
  const targetKind = kindOf(target);
  const kindMismatch = !!sourceKind && !!targetKind && sourceKind !== targetKind;
  const ready = !!source?.database && !!target?.database && !kindMismatch;
  const pairKey = ready ? prefsKey(source!, target!) : null;

  // What was remembered for the pair (pairings first: they decide which tables there are).
  useEffect(() => {
    setPrefsFor(null);
    if (!pairKey) {
      setTables(null);
      setTablesFor(null);
      return;
    }
    let cancelled = false;
    void dataApi
      .prefsGet(pairKey)
      .catch(() => null)
      .then((prefs) => {
        if (cancelled) return;
        setSaved(prefs);
        setPairings(restorePairings(prefs));
        setTrimTrailing(prefs?.trimTrailing ?? false);
        setPrefsFor(pairKey);
      });
    return () => {
      cancelled = true;
    };
  }, [pairKey]);

  // The tables of the pair; listed again when a pairing changes (choices made stay).
  const savedRef = useRef(saved);
  savedRef.current = saved;
  const tablesForRef = useRef(tablesFor);
  tablesForRef.current = tablesFor;
  const pairingSig = useMemo(() => JSON.stringify(pairingOptions(pairings)), [pairings]);
  useEffect(() => {
    if (!pairKey || prefsFor !== pairKey || !source || !target) return;
    let cancelled = false;
    setBusy(tr("dataDiff.readingTablesBothSides"));
    setError(null);
    void (async () => {
      try {
        const list = await dataApi.tables(source, target, JSON.parse(pairingSig));
        if (cancelled) return;
        const same = tablesForRef.current === pairKey;
        const restored = restoreChoices(list.tables, savedRef.current, same ? null : onlyTables.current);
        setTables(list.tables);
        setTablesFor(pairKey);
        setChoices((prev) => (same ? Object.fromEntries(Object.entries(restored).map(([n, c]) => [n, prev[n] ?? c])) : restored));
        if (!same) onlyTables.current = null;
      } catch (e) {
        if (!cancelled) {
          setTables(null);
          setTablesFor(null);
          setError(toDbError(e));
        }
      } finally {
        if (!cancelled) setBusy(null);
      }
    })();
    return () => {
      cancelled = true;
    };
    // The sides as values: a new object for the same pair must not reload.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pairKey, prefsFor, pairingSig]);

  /** Changes how a table is paired, and remembers it for the pair at once. */
  const changePairings = (next: Pairings) => {
    setPairings(next);
    if (!source || !target || !pairKey) return;
    const prefs = toPrefs(source, target, choices, trimTrailing, saved, next);
    setSaved(prefs);
    void dataApi.prefsSave(pairKey, prefs).catch(() => {});
  };
  const pair = (name: string, f: (p: Pairing) => Pairing) => changePairings(setPairing(pairings, name, f));
  const clearPairings = async () => {
    const n = Object.keys(pairings).length;
    const ok = await confirmAction({
      title: tr("dataDiff.clearManualPairings"),
      message: tr("dataDiff.pairingsSavedSourceTargetTables", { n }),
      confirmLabel: tr("sidebar.clear"),
    });
    if (ok) changePairings({});
  };

  // Progress of the running comparison / sync.
  const runId = run?.id ?? null;
  useEffect(() => {
    if (!runId) return;
    const un = listen<Progress>("data-diff://progress", (e) => {
      if (e.payload.jobId === runId) setRun((r) => (r && r.id === runId ? { ...r, progress: e.payload } : r));
    });
    return () => {
      void un.then((f) => f());
    };
  }, [runId]);

  // The comparison's temporary file goes with the tab.
  const resultId = useRef<string | null>(null);
  useEffect(() => {
    const prev = resultId.current;
    resultId.current = result?.id ?? null;
    if (prev && prev !== result?.id) void dataApi.close(prev).catch(() => {});
  }, [result?.id]);
  useEffect(
    () => () => {
      if (resultId.current) void dataApi.close(resultId.current).catch(() => {});
    },
    [],
  );

  useEffect(() => {
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(null), 2500);
    return () => window.clearTimeout(t);
  }, [notice]);

  const swapped = !!compared && !(sameSide(source, compared.source) && sameSide(target, compared.target));
  // Or one of the connections was pointed at another database.
  const moved = useMoved(result?.id, dataApi.moved);
  const stale = swapped || (!!compared && moved);

  useEffect(() => {
    const text = run ? (run.kind === "compare" ? tr("dataDiff.comparingData") : tr("dataDiff.syncingData")) : busy;
    // A result of another pair is not shown in the status bar.
    patchTab(tab.id, { busy: !!text, status: text ? { text } : result && !stale ? { text: summaryText(result), tone: "muted" } : null });
  }, [busy, run, result, stale, tab.id, patchTab]);
  const options = useMemo(() => buildOptions(choices, trimTrailing, pairings), [choices, trimTrailing, pairings]);
  const canCompare = ready && tablesFor === pairKey && options.tables.length > 0 && !busy && !run;

  const pickSource = (x: Side | null) => {
    setSource(x);
    if (x && target && kindOf(x) !== kindOf(target)) setTarget(null);
    setMode("setup");
  };
  const pickTarget = (x: Side | null) => {
    setTarget(x);
    if (x && source && kindOf(x) !== kindOf(source)) setSource(null);
    setMode("setup");
  };
  const swap = () => {
    setSource(target);
    setTarget(source);
    setMode("setup");
  };

  const compare = async () => {
    if (!source || !target || !canCompare) return;
    const id = newRunId();
    setRun({ kind: "compare", id, progress: null });
    setError(null);
    try {
      const r = await dataApi.compare(source, target, options, id);
      setResult(r);
      setCompared({ source, target });
      setPicks(await dataApi.pick(r.id));
      setScript(null);
      setSync(null);
      setDetail(null);
      setMode("overview");
      const prefs = toPrefs(source, target, choices, trimTrailing, saved, pairings);
      setSaved(prefs);
      void dataApi.prefsSave(prefsKey(source, target), prefs).catch(() => {});
    } catch (e) {
      setError(toDbError(e));
    } finally {
      setRun(null);
    }
  };

  const cancelRun = () => {
    if (run) void dataApi.cancel(run.id);
  };

  const pick = async (table: string | null, op: PickOp | null) => {
    if (!result) return;
    try {
      setPicks(await dataApi.pick(result.id, table, op));
      setScript(null);
    } catch (e) {
      setError(toDbError(e));
    }
  };

  const buildScript = async () => {
    if (!result || stale) return;
    setBusy(tr("dataDiff.generatingSyncScript"));
    setError(null);
    try {
      setScript(await dataApi.script(result.id));
      setMode("script");
    } catch (e) {
      setError(toDbError(e));
    } finally {
      setBusy(null);
    }
  };

  const execute = async () => {
    if (!result || !script || !compared || stale) return;
    const t = compared.target;
    const where = sideLabel(connName(t.connId), t);
    const name = await dataApi.confirmName(t).catch(() => null);
    const p = script.picked;
    const what = tr("dataDiff.insertRowsUpdateRowsDelete", { insert: formatCount(p.insert), update: formatCount(p.update), delete: formatCount(p.delete), tablesCount: script.tables.length });
    const nonTx = script.nonTransactional.length
      ? tr("dataDiff.noteDontSupportTransactionsRows", { nonTransactional: script.nonTransactional.join(tr("common.listSep")) })
      : "";
    const message = tr("dataDiff.wholeSyncRunsOneTransaction", { where, what, nonTx });
    // 1.12.0: the rows about to change are backed up first (the line says what).
    const backup = await import("@/lib/backup")
      .then(async (m) =>
        m.planLines([
          await m.planForTables(
            t.connId,
            t.database,
            "dataSync",
            script.tables.map(([n]) => ({ schema: t.schema, name: n, effect: "data" as const })),
          ),
        ]),
      )
      .catch(() => []);
    const ok = name
      ? await confirmAction({ title: tr("dataDiff.syncDataProductionDatabase"), message, tone: "prod", typeToConfirm: name, typeLabel: tr("dataDiff.typeTargetDatabaseName"), confirmLabel: tr("common.run"), backup })
      : await confirmAction({
          title: tr("dataDiff.runDataSync"),
          message,
          tone: p.delete > 0 || nonTx ? "danger" : "default",
          confirmLabel: tr("common.run"),
          backup,
        });
    if (!ok) return;
    const id = newRunId();
    setRun({ kind: "sync", id, progress: null });
    setError(null);
    try {
      const out = await dataApi.apply(result.id, name, id);
      setSync(out);
      setMode("result");
      if (out.after) {
        setResult(out.after);
        setPicks(await dataApi.pick(out.after.id).catch(() => []));
      }
      setScript(null);
      refreshAfter(t, script.tables.map(([n]) => n));
    } catch (e) {
      setError(toDbError(e));
    } finally {
      setRun(null);
    }
  };

  const copyScript = async () => {
    if (!result) return;
    try {
      await writeText(await dataApi.scriptText(result.id));
      setNotice(tr("dataDiff.syncScriptCopied"));
    } catch (e) {
      setError(toDbError(e));
    }
  };

  const saveScript = async () => {
    if (!result || !compared) return;
    const path = await saveDialog({
      title: tr("dataDiff.saveSyncScript"),
      defaultPath: `data-sync-${compared.target.schema ?? compared.target.database}.sql`,
      filters: [{ name: "SQL", extensions: ["sql"] }],
    });
    if (!path) return;
    try {
      await dataApi.scriptSave(result.id, path);
      setNotice(tr("explain.saved", { path }));
    } catch (e) {
      setError(toDbError(e));
    }
  };

  const openInQuery = async () => {
    if (!result || !compared) return;
    try {
      const sql = await dataApi.scriptText(result.id);
      useTabs.getState().newQuery({ connId: compared.target.connId, database: compared.target.database, sql, from: moved ? UNKNOWN_PLACE : undefined });
    } catch (e) {
      setError(toDbError(e));
    }
  };

  const detailTable = result?.tables.find((t) => t.name === detail) ?? null;
  const total = totals(picks);

  return (
    <div className={cn("flex h-full min-h-0 flex-col bg-background", !active && "hidden")}>
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border px-3 py-2">
        <SidePicker label={tr("dataDiff.source")} value={source} onChange={pickSource} />
        <Button variant="ghost" size="icon-sm" title={tr("dataDiff.swapSourceTarget")} onClick={swap} disabled={(!source && !target) || !!run}>
          <ArrowLeftRight />
        </Button>
        <SidePicker label={tr("dataDiff.target")} value={target} onChange={pickTarget} />
        <div className="ml-auto flex items-center gap-1.5">
          {result && mode !== "setup" && (
            <Button variant="ghost" size="sm" onClick={() => setMode("setup")} disabled={!!run} title={tr("dataDiff.chooseTablesCompareOptions")}>
              <Settings2 />
              {tr("transfer.tablesLabel")}</Button>
          )}
          {result && mode === "setup" && !stale && (
            <Button variant="ghost" size="sm" onClick={() => setMode("overview")} disabled={!!run} title={tr("dataDiff.backComparisonResults")}>
              <ArrowLeft />
              {tr("dataDiff.results")}</Button>
          )}
          <Button size="sm" onClick={() => void compare()} disabled={!canCompare}>
            {run?.kind === "compare" ? <Loader2 className="animate-spin" /> : <Diff />}
            {result && !stale ? tr("dataDiff.compareAgain") : tr("explain.compare")}
          </Button>
        </div>
      </div>
      {kindMismatch && <Banner tone="warning">{tr("dataDiff.sourceTargetDifferentKindsDatabase")}</Banner>}
      {ready && sameSide(source, target) && <Banner tone="muted">{tr("dataDiff.sourceTargetSameDatabaseResult")}</Banner>}
      {error && (
        <Banner tone="error" onClose={() => setError(null)}>
          <span className="font-medium">{error.message}</span>
          {error.detail && <span className="ml-1.5 opacity-80">{error.detail}</span>}
          {error.hint && <span className="ml-1.5 opacity-80">{error.hint}</span>}
        </Banner>
      )}
      {notice && <Banner tone="success">{notice}</Banner>}
      {swapped && compared && !run && mode !== "setup" && (
        <Banner tone="warning">
          {tr("dataDiff.sourceTargetHasChangedBelow", { source: sideLabel(connName(compared.source.connId), compared.source), target: sideLabel(connName(compared.target.connId), compared.target) })}</Banner>
      )}
      {!swapped && stale && !run && mode !== "setup" && <Banner tone="warning">{tr("dataDiff.connectionChangedCompareAgain")}</Banner>}

      <div className="min-h-0 flex-1">
        {run ? (
          <RunView run={run} onCancel={cancelRun} />
        ) : mode === "result" && sync && compared ? (
          <ResultView sync={sync} target={sideLabel(connName(compared.target.connId), compared.target)} onBack={() => setMode("overview")} />
        ) : mode === "script" && script && compared ? (
          <ScriptView
            script={script}
            target={sideLabel(connName(compared.target.connId), compared.target)}
            busy={!!busy}
            stale={stale}
            onBack={() => setMode("overview")}
            onCopy={() => void copyScript()}
            onSave={() => void saveScript()}
            onOpen={() => void openInQuery()}
            onRun={() => void execute()}
          />
        ) : mode === "table" && result && detailTable ? (
          <TableDetail
            key={`${result.id}:${detailTable.name}`}
            resultId={result.id}
            table={detailTable}
            picks={picks.find((p) => p.name === detailTable.name) ?? null}
            onPick={(op) => pick(detailTable.name, op)}
            onBack={() => setMode("overview")}
          />
        ) : mode !== "setup" && result && compared ? (
          <Overview
            result={result}
            compared={compared}
            connName={connName}
            picks={picks}
            total={total}
            busy={!!busy}
            stale={stale}
            onOpen={(name) => {
              setDetail(name);
              setMode("table");
            }}
            onPick={(table, on) => void pick(table, { op: "table", on })}
            onScript={() => void buildScript()}
          />
        ) : tables && tablesFor === pairKey ? (
          <Setup
            tables={tables}
            choices={choices}
            setChoices={setChoices}
            trimTrailing={trimTrailing}
            setTrimTrailing={setTrimTrailing}
            query={query}
            setQuery={setQuery}
            open={open}
            setOpen={setOpen}
            pairings={pairings}
            pair={pair}
            onClearPairings={() => void clearPairings()}
          />
        ) : (
          <EmptyState busy={busy} />
        )}
      </div>
    </div>
  );
}

function summaryText(r: DataDiffResult): string {
  const rows = r.tables.reduce((n, t) => n + diffCount(t.counts), 0);
  const tables = r.tables.filter((t) => diffCount(t.counts) > 0).length;
  return tr("dataDiff.tables", { summary: rows ? tr("dataDiff.tablesDifferRowsTotal", { tables, rows: formatCount(rows) }) : tr("dataDiff.noDifferences"), tablesCount: r.tables.length, elapsedMs: formatMs(r.elapsedMs) });
}

/** After a sync: the target's open table tabs read their rows again. */
function refreshAfter(target: Side, tables: string[]) {
  const tabs = useTabs.getState();
  for (const name of tables) void tabs.tableChanged(target.connId, { database: target.database, schema: target.schema, name });
  notifyHistory();
}

function EmptyState({ busy }: { busy: string | null }) {
  return (
    <div className="flex h-full flex-col items-center justify-center gap-3 px-8 text-center">
      {busy ? (
        <>
          <Loader2 className="size-5 animate-spin text-muted-foreground" />
          <div className="text-[13px] text-muted-foreground">{busy}</div>
        </>
      ) : (
        <>
          <Diff className="size-8 text-muted-foreground/60" />
          <div className="text-[14px] font-medium">{tr("dataDiff.compareDataTwoDatabases")}</div>
          <div className="max-w-[480px] text-[12.5px] leading-relaxed text-muted-foreground">
            {tr("dataDiff.chooseSourceTargetSameKind")}</div>
        </>
      )}
    </div>
  );
}

// ---- Choosing the tables ----------------------------------------------------------------------------

function Setup(props: {
  tables: TableInfo[];
  choices: Record<string, TableChoice>;
  setChoices: (f: (c: Record<string, TableChoice>) => Record<string, TableChoice>) => void;
  trimTrailing: boolean;
  setTrimTrailing: (v: boolean) => void;
  query: string;
  setQuery: (s: string) => void;
  open: string | null;
  setOpen: (s: string | null) => void;
  pairings: Pairings;
  pair: (name: string, f: (p: Pairing) => Pairing) => void;
  onClearPairings: () => void;
}) {
  const { tables, choices, setChoices, pair } = props;
  const q = props.query.trim().toLowerCase();
  const hit = (t: TableInfo) => !q || t.name.toLowerCase().includes(q) || !!t.target?.toLowerCase().includes(q);
  const comparable = tables.filter((t) => t.reason === null && hit(t));
  const others = tables.filter((t) => t.reason !== null && hit(t));
  const freeTargets = pairableTargets(tables);
  const pairedN = Object.keys(props.pairings).length;
  const total = Object.keys(choices).length;
  const checked = Object.values(choices).filter((c) => c.checked).length;
  const set = (name: string, f: (c: TableChoice) => TableChoice) => setChoices((all) => ({ ...all, [name]: f(all[name]) }));
  const setAll = (on: boolean) =>
    setChoices((all) => {
      const n = { ...all };
      for (const t of comparable) n[t.name] = { ...n[t.name], checked: on };
      return n;
    });
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border px-3 py-1.5">
        <div className="relative">
          <Search className="pointer-events-none absolute top-1/2 left-2 size-3.5 -translate-y-1/2 text-muted-foreground" />
          <Input className="h-7 w-[200px] pl-7 text-[12.5px]" placeholder={tr("dataDiff.searchTables")} value={props.query} onChange={(e) => props.setQuery(e.target.value)} />
        </div>
        <Button variant="ghost" size="sm" onClick={() => setAll(true)}>
          {tr("conn.selectAll")}</Button>
        <Button variant="ghost" size="sm" onClick={() => setAll(false)}>
          {tr("conn.selectNone")}</Button>
        <span className="text-[12px] text-muted-foreground">
          {tr("dataDiff.tablesSelected", { checked, total })}</span>
        <label className="ml-auto inline-flex items-center gap-1.5 text-[12.5px]" title={tr("dataDiff.countEqualOffDefault")}>
          <input type="checkbox" className="size-3.5 accent-primary" checked={props.trimTrailing} onChange={(e) => props.setTrimTrailing(e.target.checked)} />
          {tr("dataDiff.ignoreTrailingSpacesStrings")}</label>
        {pairedN > 0 && (
          <Button variant="ghost" size="sm" title={tr("dataDiff.clearTablePairingsColumnPairings")} onClick={props.onClearPairings}>
            <Unlink />
            {tr("dataDiff.clearManual", { pairedN })}</Button>
        )}
      </div>
      <div className="min-h-0 flex-1 overflow-auto">
        {comparable.length === 0 && others.length === 0 && (
          <div className="px-3 py-10 text-center text-[12.5px] text-muted-foreground">{q ? tr("dataDiff.noMatchingTables") : tr("dataDiff.noTablesSameNameBoth")}</div>
        )}
        {comparable.map((t) => {
          const c = choices[t.name];
          if (!c) return null;
          const isOpen = props.open === t.name;
          return (
            <div key={t.name} className="border-b border-border/60">
              <div className="flex items-center gap-2 px-3 py-1.5 hover:bg-muted/40">
                <input
                  type="checkbox"
                  className="size-3.5 accent-primary"
                  checked={c.checked}
                  onChange={(e) => set(t.name, (x) => ({ ...x, checked: e.target.checked }))}
                  aria-label={tr("dataDiff.compare", { name: t.name })}
                />
                <button className="flex min-w-0 flex-1 items-center gap-2 text-left" onClick={() => props.setOpen(isOpen ? null : t.name)}>
                  <span className="truncate font-mono text-[12.5px]">{t.name}</span>
                  {t.target && <span className="truncate font-mono text-[12px] text-muted-foreground">→ {t.target}</span>}
                  <MatchChip info={t} />
                  {t.estRows > 0 && <span className="shrink-0 text-[11.5px] text-muted-foreground">{tr("dataDiff.aboutRows", { estRows: formatCount(t.estRows) })}</span>}
                  {c.ignore.length > 0 && <Chip>{tr("dataDiff.columnsIgnored", { ignoreCount: c.ignore.length })}</Chip>}
                  {c.filter.trim() && <Chip>WHERE</Chip>}
                  {t.columnPairs.length > 0 && <Chip>{tr("dataDiff.columnsPairedManually", { columnPairsCount: t.columnPairs.length })}</Chip>}
                  {t.notCompared.length > 0 && <Chip tone="warning">{tr("dataDiff.columnsNotCompared", { notComparedCount: t.notCompared.length })}</Chip>}
                </button>
                <Button variant="ghost" size="icon-sm" title={tr("dataDiff.compareOptions")} onClick={() => props.setOpen(isOpen ? null : t.name)}>
                  <Settings2 />
                </Button>
              </div>
              {isOpen && <TableOptionsEditor info={t} choice={c} onChange={(f) => set(t.name, f)} pair={(f) => pair(t.name, f)} />}
            </div>
          );
        })}
        {others.length > 0 && (
          <div className="px-3 pt-3 pb-1 text-[11.5px] font-medium text-muted-foreground">{tr("dataDiff.tablesCantCompared", { othersCount: others.length })}</div>
        )}
        {others.map((t) => (
          <div key={`${t.onlyIn ?? ""}:${t.name}`} className="border-b border-border/60 px-3 py-1.5 text-muted-foreground">
            <div className="selectable flex items-center gap-2">
              <span className="font-mono text-[12.5px]">{t.name}</span>
              {t.target && <span className="font-mono text-[12px]">→ {t.target}</span>}
              <span className="min-w-0 flex-1 text-[11.5px]">{t.reason}</span>
              {t.onlyIn === "source" && freeTargets.length > 0 && (
                <select
                  className="h-6 max-w-[220px] rounded-md border border-border bg-background px-1 text-[12px] text-foreground"
                  value=""
                  aria-label={tr("dataDiff.pairTableTarget", { name: t.name })}
                  onChange={(e) => e.target.value && pair(t.name, (p) => ({ ...p, target: e.target.value, columns: [] }))}
                >
                  <option value="">{tr("dataDiff.pairTargetTable")}</option>
                  {freeTargets.map((n) => (
                    <option key={n} value={n}>
                      {n}
                    </option>
                  ))}
                </select>
              )}
              {t.onlyIn === null && (props.pairings[t.name]?.key.length ?? 0) > 0 && (
                <Button variant="ghost" size="sm" onClick={() => pair(t.name, (p) => ({ ...p, key: [] }))}>
                  {tr("dataDiff.clearManualKey")}</Button>
              )}
              {t.target && (
                <Button variant="ghost" size="sm" onClick={() => pair(t.name, (p) => ({ ...p, target: null, columns: [] }))}>
                  <Unlink />
                  {tr("dataDiff.unpair")}</Button>
              )}
            </div>
            {/* A pair that cannot be compared yet: pairing columns may fix it. */}
            {t.onlyIn === null && t.sourceColumns.length > 0 && (
              <ColumnPairsEditor info={t} pair={(f) => pair(t.name, f)} />
            )}
          </div>
        ))}
      </div>
    </div>
  );
}

function Chip({ children, tone }: { children: ReactNode; tone?: "warning" }) {
  return (
    <span className={cn("shrink-0 rounded px-1.5 py-px text-[10.5px]", tone === "warning" ? "bg-warning/12 text-warning" : "bg-muted text-muted-foreground")}>
      {children}
    </span>
  );
}

/** How the rows of a table are matched: its key, key columns picked by hand, or whole rows. */
function MatchChip({ info }: { info: TableInfo }) {
  if (info.matchBy === "row")
    return (
      <span className="shrink-0" title={tr("dataDiff.noPrimaryKeyNonNull")}>
        <Chip tone="warning">{tr("dataDiff.wholeRowMatch")}</Chip>
      </span>
    );
  return (
    <span className="shrink-0 text-[11.5px] text-muted-foreground" title={info.matchBy === "manual" ? tr("dataDiff.manuallyChosenKeyColumns") : tr("dataDiff.matched", { matchText: info.matchText })}>
      {info.matchBy === "manual" ? tr("dataDiff.manualKey") : info.primaryKey ? tr("dataDiff.key") : info.matchText.replace(/ \(.*$/, "")} ({info.key.join(", ")})
    </span>
  );
}

/** Source columns without a same-name target column, each with a target column to pair. */
function ColumnPairsEditor({ info, pair }: { info: TableInfo; pair: (f: (p: Pairing) => Pairing) => void }) {
  const rows = columnChoices(info);
  if (rows.length === 0) return null;
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 py-1">
      <span className="text-xs text-muted-foreground">{tr("dataDiff.columnPairing", { targetTable: info.target ? tr("dataDiff.targetTable", { target: info.target }) : "" })}</span>
      {rows.map((r) => (
        <label key={r.source} className="inline-flex items-center gap-1 font-mono text-[12px] text-foreground">
          {r.source}
          <span className="text-muted-foreground">→</span>
          <select
            className="h-6 rounded-md border border-border bg-background px-1 font-mono text-[12px]"
            value={r.paired ?? ""}
            aria-label={tr("dataDiff.targetColumnSourceColumn", { source: r.source })}
            onChange={(e) => pair((p) => pairColumn(p, r.source, e.target.value || null))}
          >
            <option value="">{tr("dataDiff.notPaired")}</option>
            {r.options.map((o) => (
              <option key={o} value={o}>
                {o}
              </option>
            ))}
          </select>
        </label>
      ))}
    </div>
  );
}

function TableOptionsEditor({
  info,
  choice,
  onChange,
  pair,
}: {
  info: TableInfo;
  choice: TableChoice;
  onChange: (f: (c: TableChoice) => TableChoice) => void;
  pair: (f: (p: Pairing) => Pairing) => void;
}) {
  const ignorable = info.columns.filter((c) => !info.key.includes(c));
  // A key picked by hand only for tables without one of their own.
  const pickKey = info.matchBy !== "key";
  const manual = info.matchBy === "manual" ? info.key : [];
  return (
    <div className="flex flex-col gap-2 bg-muted/30 px-9 pt-1 pb-2.5 text-[12.5px]">
      <div className="text-[11.5px] text-muted-foreground">
        {tr("dataDiff.rowMatching", { matchBy: info.matchBy === "row" ? tr("dataDiff.wholeRowRowsEveryColumn") : info.matchText })}
        {info.target && (
          <>
            {trx("dataDiff.pairedManuallyTargetTable", { target: <span className="font-mono">{info.target}</span> })}<button className="ml-2 text-primary hover:underline" onClick={() => pair((p) => ({ ...p, target: null, columns: [] }))}>
              {tr("dataDiff.unpair")}</button>
          </>
        )}
      </div>
      {pickKey && (
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
          <span className="text-xs text-muted-foreground" title={tr("dataDiff.noneMatchWholeRows")}>
            {tr("dataDiff.keyColumns")}</span>
          {info.keyChoices.map((c) => (
            <label key={c} className="inline-flex items-center gap-1 font-mono text-[12px]">
              <input
                type="checkbox"
                className="size-3.5 accent-primary"
                checked={manual.includes(c)}
                onChange={(e) =>
                  pair((p) => ({ ...p, key: e.target.checked ? info.keyChoices.filter((k) => k === c || p.key.includes(k)) : p.key.filter((k) => k !== c) }))
                }
              />
              {c}
            </label>
          ))}
          <span className="text-[11.5px] text-muted-foreground">{tr("dataDiff.noneChosenWholeRowsMatched")}</span>
        </div>
      )}
      <ColumnPairsEditor info={info} pair={pair} />
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
        <span className="text-xs text-muted-foreground">{tr("dataDiff.columnsNot")}</span>
        {ignorable.length === 0 && <span className="text-xs text-muted-foreground">{tr("dataDiff.keyColumnsOnly")}</span>}
        {ignorable.map((c) => (
          <label key={c} className="inline-flex items-center gap-1 font-mono text-[12px]">
            <input
              type="checkbox"
              className="size-3.5 accent-primary"
              checked={choice.ignore.includes(c)}
              onChange={(e) => onChange((x) => ({ ...x, ignore: e.target.checked ? [...x.ignore, c] : x.ignore.filter((y) => y !== c) }))}
            />
            {c}
          </label>
        ))}
      </div>
      <div className="flex items-center gap-2">
        <span className="shrink-0 text-xs text-muted-foreground">WHERE</span>
        <Input
          className="h-7 max-w-[520px] font-mono text-xs"
          placeholder={tr("dataDiff.onlyCompareRowsMatchingCondition")}
          value={choice.filter}
          spellCheck={false}
          onChange={(e) => onChange((x) => ({ ...x, filter: e.target.value }))}
        />
      </div>
      {info.notCompared.map((n) => (
        <div key={n.column} className="text-[11.5px] text-warning">
          {trx("dataDiff.columnIsntCompared", { column: <span className="font-mono">{n.column}</span>, reason: n.reason })}
        </div>
      ))}
      {info.notes.map((n) => (
        <div key={n} className="text-[11.5px] text-muted-foreground">
          {n}
        </div>
      ))}
    </div>
  );
}

// ---- Running ------------------------------------------------------------------------------------------

function RunView({ run, onCancel }: { run: Run; onCancel: () => void }) {
  const p = run.progress;
  const frac = p?.totalRows ? Math.min(1, p.rows / p.totalRows) : null;
  // After the sync commits, the same run re-compares the synced tables.
  const again = run.kind === "sync" && p?.phase === "compareAgain";
  const comparing = run.kind === "compare" || again;
  return (
    <div className="flex h-full flex-col items-center justify-center gap-3 px-8 text-center">
      <Loader2 className="size-5 animate-spin text-muted-foreground" />
      <div className="text-[14px] font-medium">{run.kind === "compare" ? tr("dataDiff.comparingDataTitle") : tr("dataDiff.syncingDataOneTransaction")}</div>
      <div className="text-[12.5px] text-muted-foreground">
        {p?.stage || tr("transfer.preparing")}
        {comparing && p && p.itemsTotal > 0 && (
          <span className="ml-2">
            {tr("dataDiff.table", { Math: Math.min(p.itemsDone + 1, p.itemsTotal), itemsTotal: p.itemsTotal })}</span>
        )}
      </div>
      <div className="h-1.5 w-[320px] overflow-hidden rounded-full bg-muted">
        <div
          className={cn("h-full rounded-full bg-primary transition-[width]", frac === null && "w-1/3 animate-pulse")}
          style={frac !== null ? { width: `${Math.max(2, frac * 100)}%` } : undefined}
        />
      </div>
      <div className="text-[12px] text-muted-foreground tabular-nums">
        {p ? (comparing ? tr("dataDiff.rowsCompared", { rows: formatCount(p.rows) }) : tr("dataDiff.rowsSynced", { rows: formatCount(p.rows) })) : ""}
        {p?.totalRows ? ` / ${comparing ? tr("dataDiff.about") : ""}${formatCount(p.totalRows)}` : ""}
        {comparing && p && p.errors > 0 ? tr("dataDiff.rowsDiffer", { errors: formatCount(p.errors) }) : ""}
      </div>
      <Button variant="secondary" size="sm" onClick={onCancel}>
        <X />
        {run.kind === "compare" ? tr("dataDiff.stopComparing") : again ? tr("dataDiff.stopComparingAgainSyncCommitted") : tr("dataDiff.cancelRollBack")}
      </Button>
    </div>
  );
}

// ---- The results --------------------------------------------------------------------------------------

function Overview(props: {
  result: DataDiffResult;
  compared: { source: Side; target: Side };
  connName: (id: string) => string;
  picks: TablePicks[];
  total: Picked;
  busy: boolean;
  stale: boolean;
  onOpen: (table: string) => void;
  onPick: (table: string, on: boolean) => void;
  onScript: () => void;
}) {
  const { result } = props;
  const sorted = sortTables(result.tables);
  const rows = result.tables.reduce((n, t) => n + diffCount(t.counts), 0);
  const failed = result.tables.filter((t) => t.status === "error").length;
  const nothing = rows === 0 && failed === 0 && !result.cancelled;
  const n = props.total.insert + props.total.update + props.total.delete;
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex shrink-0 items-center gap-2 border-b border-border px-3 py-1.5 text-[12px] text-muted-foreground">
        <span className="truncate text-foreground/80">{sideLabel(props.connName(props.compared.source.connId), props.compared.source)}</span>
        <span>{tr("dataDiff.toTarget")}</span>
        <span className="truncate text-foreground/80">{sideLabel(props.connName(props.compared.target.connId), props.compared.target)}</span>
        <span className="ml-auto shrink-0">{summaryText(result)}</span>
      </div>
      {result.cancelled && <Banner tone="warning">{tr("dataDiff.comparisonStoppedTablesNotFinished")}</Banner>}
      <div className="min-h-0 flex-1 overflow-auto">
        {nothing && (
          <div className="mx-3 mt-3 flex items-center gap-2 rounded-md bg-success/10 px-3 py-2 text-[13px] font-medium text-success">
            <Check className="size-4" />
            {tr("dataDiff.noDifferencesAllRowsTables", { tablesCount: result.tables.length, sourceRows: formatCount(result.tables.reduce((n, t) => n + t.counts.sourceRows, 0)) })}</div>
        )}
        <table className="mt-1 w-full text-[12.5px]">
          <thead>
            <tr className="text-left text-[11.5px] text-muted-foreground">
              <th className="w-8 py-1.5 pl-3" title={tr("dataDiff.syncTable")} />
              <th className="py-1.5 font-medium">{tr("common.table")}</th>
              <th className="px-3 text-right font-medium">{tr("dataDiff.onlySource")}</th>
              <th className="px-3 text-right font-medium">{tr("dataDiff.onlyTarget")}</th>
              <th className="px-3 text-right font-medium">{tr("dataDiff.different")}</th>
              <th className="px-3 text-right font-medium">{tr("dataDiff.same")}</th>
              <th className="px-3 text-right font-medium">{tr("dataDiff.time")}</th>
            </tr>
          </thead>
          <tbody>
            {sorted.map((t) => {
              const d = diffCount(t.counts);
              const p = props.picks.find((x) => x.name === t.name);
              const clickable = t.status === "done" && d > 0;
              return (
                <tr
                  key={t.name}
                  className={cn("border-t border-border/60", clickable && "cursor-default hover:bg-muted/40")}
                  onClick={clickable ? () => props.onOpen(t.name) : undefined}
                >
                  <td className="py-1.5 pl-3" onClick={(e) => e.stopPropagation()}>
                    {clickable && p && (
                      <input type="checkbox" className="size-3.5 accent-primary" checked={p.on} onChange={(e) => props.onPick(t.name, e.target.checked)} aria-label={tr("dataDiff.sync", { name: t.name })} />
                    )}
                  </td>
                  <td className="py-1.5">
                    <div className="flex items-center gap-2">
                      <span className="font-mono">{t.name}</span>
                      {t.target && <span className="font-mono text-[12px] text-muted-foreground">→ {t.target}</span>}
                      <span className="text-[11px] text-muted-foreground" title={tr("dataDiff.rowMatchingLabel")}>
                        {tr("dataDiff.by", { matchText: t.matchText })}
                      </span>
                      {t.status === "done" && d === 0 && <Check className="size-3.5 text-success" />}
                      {t.filter && <Chip>WHERE</Chip>}
                      {t.notCompared.length > 0 && (
                        <span title={t.notCompared.map((x) => tr("dataDiff.columnColonReason", { column: x.column, reason: x.reason })).join("\n")}>
                          <Chip tone="warning">{tr("dataDiff.notcomparedcountNot", { notComparedCount: t.notCompared.length })}</Chip>
                        </span>
                      )}
                      {clickable && <ChevronRight className="size-3.5 text-muted-foreground" />}
                    </div>
                    {t.status === "error" && t.error && <div className="selectable text-[11.5px] text-destructive">{t.error.message}</div>}
                    {(t.status === "pending" || t.status === "cancelled") && <div className="text-[11.5px] text-muted-foreground">{tr("dataDiff.incomplete")}</div>}
                    {p && clickable && p.picked.insert + p.picked.update + p.picked.delete > 0 && (
                      <div className="text-[11px] text-muted-foreground">{tr("dataDiff.syncPicked", { picked: pickedText(p.picked) })}</div>
                    )}
                  </td>
                  <Num n={t.counts.onlySource} className="text-success" />
                  <Num n={t.counts.onlyTarget} className="text-destructive" />
                  <Num n={t.counts.different} className="text-warning" />
                  <Num n={t.counts.same} className="text-muted-foreground" />
                  <td className="px-3 text-right text-[11.5px] text-muted-foreground tabular-nums">{t.status === "done" ? formatMs(t.elapsedMs) : ""}</td>
                </tr>
              );
            })}
          </tbody>
        </table>
        {result.skipped.length > 0 && (
          <div className="px-3 pt-4 pb-3">
            <div className="mb-1 text-[11.5px] font-medium text-muted-foreground">{tr("dataDiff.noTablesCompared")}</div>
            {result.skipped.map((s) => (
              <div key={s.name} className="selectable text-[12px] text-muted-foreground">
                {trx("dataDiff.nameColonReason", { name: <span className="font-mono text-foreground/80">{s.name}</span>, reason: s.reason })}
              </div>
            ))}
          </div>
        )}
      </div>
      <div className="flex shrink-0 items-center gap-3 border-t border-border px-3 py-2">
        <span className="text-[12.5px] text-muted-foreground">
          {n > 0 ? tr("dataDiff.will", { total: pickedText(props.total) }) : tr("dataDiff.noRowsCheckedSync")}
          {props.total.delete === 0 && result.tables.some((t) => t.counts.onlyTarget > 0) && tr("dataDiff.rowsOnlyTargetArentDeleted")}
        </span>
        <Button className="ml-auto" size="sm" disabled={n === 0 || props.busy || props.stale} onClick={props.onScript}>
          {props.busy ? <Loader2 className="animate-spin" /> : <Play />}
          {tr("dataDiff.generateSyncScript")}</Button>
      </div>
    </div>
  );
}

function Num({ n, className }: { n: number; className?: string }) {
  return <td className={cn("px-3 text-right tabular-nums", n > 0 ? className : "text-muted-foreground/50")}>{formatCount(n)}</td>;
}

// ---- One table's differing rows -----------------------------------------------------------------------

const PAGE = 100;
const KINDS: RowKind[] = [ONLY_SOURCE, ONLY_TARGET, DIFFERENT];

function TableDetail(props: {
  resultId: string;
  table: TableResult;
  picks: TablePicks | null;
  onPick: (op: PickOp) => Promise<void>;
  onBack: () => void;
}) {
  const { table } = props;
  const c = table.counts;
  const count: Record<RowKind, number> = { 0: c.onlySource, 1: c.onlyTarget, 2: c.different };
  const [kinds, setKinds] = useState<RowKind[]>(KINDS.filter((k) => count[k] > 0));
  const [offset, setOffset] = useState(0);
  const [page, setPage] = useState<RowsPage | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [nonce, setNonce] = useState(0);

  useEffect(() => {
    let cancelled = false;
    dataApi
      .rows(props.resultId, table.name, kinds, offset, PAGE)
      .then((p) => !cancelled && (setPage(p), setError(null)))
      .catch((e) => !cancelled && setError(toDbError(e).message));
    return () => {
      cancelled = true;
    };
  }, [props.resultId, table.name, kinds, offset, nonce]);

  const toggleKind = (k: RowKind) => {
    setOffset(0);
    setKinds((ks) => (ks.includes(k) ? ks.filter((x) => x !== k) : KINDS.filter((x) => x === k || ks.includes(x))));
  };
  const pick = async (op: PickOp) => {
    await props.onPick(op);
    setNonce((n) => n + 1);
  };

  const total = page?.total ?? 0;
  const p = props.picks;
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border px-3 py-1.5">
        <Button variant="ghost" size="sm" onClick={props.onBack}>
          <ArrowLeft />
          {tr("dataDiff.allTables")}</Button>
        <span className="font-mono text-[12.5px] font-medium">
          {table.name}
          {table.target ? ` → ${table.target}` : ""}
        </span>
        <span className="text-[11.5px] text-muted-foreground">{tr("dataDiff.rowMatchingMatchtext", { matchText: table.matchText })}</span>
        <div className="ml-2 flex items-center gap-1">
          {KINDS.map((k) => (
            <button
              key={k}
              disabled={count[k] === 0}
              onClick={() => toggleKind(k)}
              className={cn(
                "rounded-md border px-2 py-0.5 text-[12px] disabled:opacity-40",
                kinds.includes(k) ? "border-primary/50 bg-primary/10 text-foreground" : "border-border text-muted-foreground",
              )}
            >
              {KIND_INFO[k].label} {formatCount(count[k])}
            </button>
          ))}
        </div>
        {p && (
          <div className="ml-auto flex items-center gap-3 text-[12px]">
            <span className="text-muted-foreground">{tr("dataDiff.whenSyncing")}</span>
            {([ONLY_SOURCE, DIFFERENT, ONLY_TARGET] as RowKind[]).map((k) => (
              <label key={k} className={cn("inline-flex items-center gap-1", count[k] === 0 && "opacity-40", k === ONLY_TARGET && "text-destructive")}>
                <input
                  type="checkbox"
                  className="size-3.5 accent-primary"
                  disabled={count[k] === 0}
                  checked={p.kinds[k]}
                  onChange={(e) => void pick({ op: "kind", kind: k, on: e.target.checked })}
                />
                {KIND_INFO[k].op}
                {k === ONLY_SOURCE ? tr("dataDiff.rowsOnlySource") : k === ONLY_TARGET ? tr("dataDiff.rowsOnlyTarget") : tr("dataDiff.differentRows")}
              </label>
            ))}
          </div>
        )}
      </div>
      {table.matchBy === "row" && (c.onlySource > 0 || c.onlyTarget > 0) && (
        <div className="shrink-0 border-b border-border bg-warning/8 px-3 py-1 text-[11.5px] text-muted-foreground">
          {tr("dataDiff.tableHasNoKeySo")}</div>
      )}
      {(table.notCompared.length > 0 || table.filter) && (
        <div className="shrink-0 border-b border-border px-3 py-1 text-[11.5px] text-muted-foreground">
          {table.filter && <span className="mr-3">{tr("dataDiff.onlyRowsMatchingWHERECompared", { filter: table.filter })}</span>}
          {table.notCompared.length > 0 && <span>{tr("dataDiff.columnsNotComparedLabel")}{table.notCompared.map((n) => tr("dataDiff.columnWithReason", { column: n.column, reason: n.reason })).join(tr("common.listSep"))}</span>}
        </div>
      )}
      <div className="min-h-0 flex-1">
        {error ? (
          <div className="p-4 text-[12.5px] text-destructive">{error}</div>
        ) : page ? (
          <DiffGrid table={table} page={page} onPick={(seq, on) => void pick({ op: "rows", seqs: [seq], on })} />
        ) : (
          <div className="flex h-full items-center justify-center">
            <Loader2 className="size-4 animate-spin text-muted-foreground" />
          </div>
        )}
      </div>
      <div className="flex shrink-0 items-center gap-2 border-t border-border px-3 py-1.5 text-[12px] text-muted-foreground">
        <span className="inline-flex items-center gap-1">
          {trx("dataDiff.onlySourceInsert", { swatch: <span className="inline-block size-2.5 rounded-sm bg-success/30" /> })}</span>
        <span className="inline-flex items-center gap-1">
          {trx("dataDiff.onlyTargetDelete", { swatch: <span className="inline-block size-2.5 rounded-sm bg-destructive/30" /> })}</span>
        <span className="inline-flex items-center gap-1">
          {trx("dataDiff.differentValuesSourceAboveTarget", { swatch: <span className="inline-block size-2.5 rounded-sm bg-warning/40" /> })}</span>
        <span className="ml-auto tabular-nums">
          {total ? tr("dataDiff.rows", { from: formatCount(offset + 1), to: formatCount(Math.min(total, offset + PAGE)), total: formatCount(total) }) : tr("dataDiff.noRows")}
        </span>
        <Button variant="ghost" size="icon-sm" disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - PAGE))} title={tr("dataDiff.previousPage")}>
          <ChevronLeft />
        </Button>
        <Button variant="ghost" size="icon-sm" disabled={offset + PAGE >= total} onClick={() => setOffset(offset + PAGE)} title={tr("dataDiff.nextPage")}>
          <ChevronRight />
        </Button>
      </div>
    </div>
  );
}

const DIFF_COLUMNS = (t: TableResult): DiffGridColumn[] => t.columns.map((c) => ({ name: c.name, kind: c.kind, key: c.role === "key" }));

function syncKindText(r: RowOut, side: "src" | "tgt"): string {
  return r.kind === DIFFERENT ? (side === "src" ? tr("dataDiff.differentSource") : tr("dataDiff.targetInline")) : KIND_INFO[r.kind].label;
}

function DiffGrid({ table, page, onPick }: { table: TableResult; page: RowsPage; onPick: (seq: number, on: boolean) => void }) {
  const columns = useMemo(() => DIFF_COLUMNS(table), [table]);
  return <SharedDiffGrid columns={columns} rows={page.rows} kindText={syncKindText} sourceTint="insert" onPick={onPick} />;
}

// ---- The script ---------------------------------------------------------------------------------------

function ScriptView(props: {
  script: ScriptInfo;
  target: string;
  busy: boolean;
  stale: boolean;
  onBack: () => void;
  onCopy: () => void;
  onSave: () => void;
  onOpen: () => void;
  onRun: () => void;
}) {
  const { script } = props;
  const big = script.bytes > 4 * 1024 * 1024;
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border px-3 py-1.5">
        <Button variant="ghost" size="sm" onClick={props.onBack}>
          <ArrowLeft />
          {tr("dataDiff.comparisonResults")}</Button>
        <span className="text-[12.5px] font-medium">{tr("dataDiff.syncScript")}</span>
        <span className="text-[12px] text-muted-foreground">
          {tr("dataDiff.statementsTarget", { picked: pickedText(script.picked), statements: formatCount(script.statements), bytes: formatBytes(script.bytes), target: props.target })}
        </span>
        <div className="ml-auto flex items-center gap-1">
          <Button variant="ghost" size="sm" onClick={props.onCopy} disabled={big} title={big ? tr("dataDiff.scriptTooBigSaveSql") : undefined}>
            <Copy />
            {tr("common.copy")}</Button>
          <Button variant="ghost" size="sm" onClick={props.onSave}>
            <FileDown />
            {tr("dataDiff.saveSql")}</Button>
          <Button variant="ghost" size="sm" onClick={props.onOpen} disabled={big} title={big ? tr("dataDiff.scriptTooBigSaveSql") : undefined}>
            <SquareTerminal />
            {tr("dataDiff.openQueryTab")}</Button>
          <Button size="sm" variant={script.picked.delete > 0 ? "destructive" : "default"} disabled={props.busy || props.stale || script.statements === 0} onClick={props.onRun}>
            <Play />
            {tr("dataDiff.run")}</Button>
        </div>
      </div>
      <div className="min-h-0 flex-1 overflow-auto px-3 py-2.5">
        {script.warnings.length > 0 && (
          <Callout tone="error" title={tr("dataDiff.runningMayFail")}>
            {script.warnings.map((w) => (
              <div key={w}>{w}</div>
            ))}
          </Callout>
        )}
        {script.nonTransactional.length > 0 && (
          <Callout tone="warning" title={tr("dataDiff.theseTablesDontSupportTransactions")}>
            {tr("dataDiff.rowsAlreadyWrittenTheseTables", { nonTransactional: script.nonTransactional.join(tr("common.listSep")) })}</Callout>
        )}
        {script.picked.delete > 0 && (
          <Callout tone="warning" title={tr("dataDiff.deletesRowsTarget", { delete: formatCount(script.picked.delete) })}>
            {script.tables
              .filter(([, p]) => p.delete > 0)
              .map(([n, p]) => tr("dataDiff.nDelete", { n, delete: formatCount(p.delete) }))
              .join(tr("common.listSep"))}
          </Callout>
        )}
        {script.notes.map((n) => (
          <div key={n} className="mb-1 text-[12px] text-muted-foreground">
            {n}
          </div>
        ))}
        {script.truncated && (
          <div className="mb-1.5 text-[12px] text-warning">
            {tr("dataDiff.scriptOnlyBeginningShownBelow", { bytes: formatBytes(script.bytes) })}</div>
        )}
        <pre className="selectable mt-2 font-mono text-[11.5px] leading-[17px] break-all whitespace-pre-wrap">{script.preview}</pre>
        {script.truncated && <div className="py-2 text-[12px] text-muted-foreground">{tr("dataDiff.seeSavedSqlFileRest")}</div>}
      </div>
    </div>
  );
}

function Callout({ tone, title, children }: { tone: "error" | "warning"; title: string; children: ReactNode }) {
  return (
    <div
      className={cn(
        "selectable mb-2.5 rounded-md border px-3 py-2 text-[12.5px]",
        tone === "error" ? "border-destructive/40 bg-destructive/8 text-destructive" : "border-warning/40 bg-warning/10 text-warning",
      )}
    >
      <div className="mb-0.5 flex items-center gap-1.5 font-medium">
        <AlertTriangle className="size-3.5" />
        {title}
      </div>
      <div className="text-foreground/85">{children}</div>
    </div>
  );
}

// ---- After running ------------------------------------------------------------------------------------

function ResultView({ sync, target, onBack }: { sync: SyncOutcome; target: string; onBack: () => void }) {
  const { outcome: o, after } = sync;
  const left = after ? after.tables.filter((t) => diffCount(t.counts) > 0 || t.status === "error") : [];
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex shrink-0 items-center gap-2 border-b border-border px-3 py-1.5">
        <Button variant="ghost" size="sm" onClick={onBack}>
          <ArrowLeft />
          {tr("dataDiff.comparisonResults")}</Button>
        <span className="text-[12.5px] font-medium">{tr("dataDiff.syncResults")}</span>
        <span className="text-[12px] text-muted-foreground">{tr("dataDiff.targetTarget", { target })}</span>
      </div>
      <div className="min-h-0 flex-1 overflow-auto px-4 py-3">
        {o.ok ? (
          <div className="mb-3 flex items-center gap-2 text-[14px] font-medium text-success">
            <Check className="size-5" />
            {tr("dataDiff.syncDoneInsertedRowsUpdated", { inserted: formatCount(o.inserted), updated: formatCount(o.updated), deleted: formatCount(o.deleted), elapsedMs: formatMs(o.elapsedMs) })}
          </div>
        ) : o.cancelled ? (
          <div className="mb-3 flex items-center gap-2 text-[14px] font-medium text-warning">
            <RotateCcw className="size-5" />
            {tr("dataDiff.canceledEverythingRolledBackTarget")}</div>
        ) : (
          <div className="mb-3 rounded-md border border-destructive/40 bg-destructive/8 px-3 py-2 text-[12.5px]">
            <div className="flex items-center gap-1.5 font-medium text-destructive">
              <AlertTriangle className="size-4" />
              {tr("dataDiff.syncFailedEverythingRolledBack")}</div>
            {o.error && (
              <div className="selectable mt-1 text-foreground/85">
                {o.error.message}
                {o.error.detail && <div className="text-muted-foreground">{o.error.detail}</div>}
                {o.error.hint && <div className="text-muted-foreground">{o.error.hint}</div>}
              </div>
            )}
            {o.failure && (
              <div className="selectable mt-2 text-foreground/85">
                {o.failure.table && (
                  <div>
                    {trx("dataDiff.failedTable", { table: <span className="font-mono">{o.failure.table}</span> })}
                    {o.failure.key && (
                      <>
                        {trx("dataDiff.row", { key: <span className="font-mono">{o.failure.key}</span> })}
                      </>
                    )}
                  </div>
                )}
                <pre className="mt-1 max-h-[200px] overflow-auto rounded bg-muted/60 px-2 py-1 font-mono text-[11.5px] break-all whitespace-pre-wrap">{o.failure.statement}</pre>
              </div>
            )}
          </div>
        )}
        {o.ok &&
          (after ? (
            left.length === 0 ? (
              <div className="flex items-center gap-2 rounded-md bg-success/10 px-3 py-2 text-[13px] font-medium text-success">
                <Check className="size-4" />
                {tr("dataDiff.comparedAgainNoDifferences")}</div>
            ) : (
              <div className="rounded-md border border-border px-3 py-2 text-[12.5px]">
                <div className="mb-1 font-medium">{tr("dataDiff.comparedAgainStillDifferencesUncheck")}</div>
                {left.map((t) => (
                  <div key={t.name} className="selectable text-muted-foreground">
                    {trx("dataDiff.onlySourceOnlyTargetDifferent", { name: <span className="font-mono text-foreground">{t.name}</span>, onlySource: formatCount(t.counts.onlySource), onlyTarget: formatCount(t.counts.onlyTarget), different: formatCount(t.counts.different), error: t.error && tr("dataDiff.semicolonMessage", { message: t.error.message }) })}
                  </div>
                ))}
              </div>
            )
          ) : (
            sync.afterError && <div className="text-[12.5px] text-destructive">{tr("dataDiff.compareAgainFailed", { afterError: sync.afterError })}</div>
          ))}
        <div className="mt-3 text-[11.5px] text-muted-foreground">{tr("dataDiff.summaryRowWasAddedQuery")}</div>
      </div>
    </div>
  );
}
