// Structure comparison tab: pick a source and a target (same kind: MySQL, PostgreSQL or
// SQLite), compare, look at the differences object by object (in words and as side-by-side
// DDL), mark renamed columns, then preview and run the script that makes the target match
// the source. Loaded the first time the tab opens.
import { useLocalDraft } from "@/lib/localDrafts";
import { writeText } from "@/lib/clipboard";
import {
  AlertTriangle,
  ArrowLeft,
  ArrowLeftRight,
  Check,
  ChevronDown,
  ChevronRight,
  CircleDashed,
  Copy,
  Diff,
  FileDown,
  GitCompareArrows,
  Loader2,
  Play,
  RotateCcw,
  Search,
  SlidersHorizontal,
  Square,
  SquareTerminal,
  Undo2,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Input } from "@/components/ui/input";
import { api, toDbError } from "@/lib/api";
import { notifyHistory } from "@/lib/historyBus";
import {
  counts,
  DEFAULT_OPTIONS,
  defaultSelection,
  diffApi,
  type DiffOptions,
  type DiffResult,
  GROUPS,
  groupObjects,
  isLive,
  KIND_LABELS,
  lineDiff,
  type ObjectDiff,
  patterns,
  phases,
  prefsKey,
  sameSide,
  type ColumnRename,
  type Script,
  type Side,
  sideLabel,
  type Status,
  type SyncOutcome,
} from "@/lib/schemaDiff";
import type { DbError } from "@/lib/types";
import { basename, cn, formatCount } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { isDirty, reloadDesign } from "@/stores/design";
import { formatTime, notifySnapshotsChanged, shownName, type SnapshotMeta, SNAPSHOTS_CHANGED, snapshotApi } from "@/lib/schemaSnapshot";
import { saveDialog } from "@/lib/saveDialog";
import { type SchemaDiffTab, useTabs } from "@/stores/tabs";

import { DiffSidePicker, sideKind, sideReady } from "./DiffSidePicker";
import { Banner, selectClass } from "./shared";
import { UNKNOWN_PLACE } from "@/lib/place";
import { useMoved } from "@/lib/useMoved";
import { tr, trx } from "@/i18n";

type Mode = "list" | "script" | "result";

export default function SchemaDiffTabView({ tab, active }: { tab: SchemaDiffTab; active: boolean }) {
  const configs = useConnections((s) => s.configs);
  const connName = useCallback((id: string) => configs.find((c) => c.id === id)?.name ?? tr("dataDiff.deletedConnection"), [configs]);
  const patchTab = useTabs((s) => s.patchTab);

  const [source, setSource] = useState<Side | null>(null);
  const [target, setTarget] = useState<Side | null>(null);
  const [options, setOptions] = useState<DiffOptions>(DEFAULT_OPTIONS);
  const [includeText, setIncludeText] = useState("");
  const [excludeText, setExcludeText] = useState("");
  const [showOptions, setShowOptions] = useState(false);

  const [result, setResult] = useState<DiffResult | null>(null);
  const [compared, setCompared] = useState<{ source: Side; target: Side } | null>(null);
  const [checked, setChecked] = useState<Set<string>>(new Set());
  const [renames, setRenames] = useState<ColumnRename[]>([]);
  const [renameNames, setRenameNames] = useState<string[]>([]);
  const [query, setQuery] = useState("");
  const [showSame, setShowSame] = useState(false);
  const [expanded, setExpanded] = useState<Set<string>>(new Set());

  const [script, setScript] = useState<Script | null>(null);
  const [sync, setSync] = useState<SyncOutcome | null>(null);
  const [mode, setMode] = useState<Mode>("list");
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<DbError | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [snapshots, setSnapshots] = useState<SnapshotMeta[]>([]);
  /** The comparison running a `.sql` file (to stop it). */
  const [runId, setRunId] = useState<string | null>(null);
  // A comparison (running or done) lives here only: a language switch would drop it.
  useLocalDraft(!!runId || !!result, tr("settings.draftTab", { title: tab.title }));
  const runAfterPreset = useRef(false);

  // Snapshots for the pickers and labels; read again when one is saved or deleted.
  useEffect(() => {
    const load = () => void snapshotApi.list().then(setSnapshots, () => {});
    load();
    window.addEventListener(SNAPSHOTS_CHANGED, load);
    return () => window.removeEventListener(SNAPSHOTS_CHANGED, load);
  }, []);
  useEffect(() => {
    if (active) void snapshotApi.list().then(setSnapshots, () => {});
  }, [active]);
  const snapName = useCallback((id: string | null | undefined) => {
    const m = snapshots.find((x) => x.id === id);
    return m ? `${shownName(m)}` : undefined;
  }, [snapshots]);
  const label = useCallback((x: Side) => sideLabel(connName(x.connId), x, snapName(x.snapshot)), [connName, snapName]);

  const fullOptions = useCallback(
    (o: DiffOptions = options): DiffOptions => ({ ...o, include: patterns(includeText), exclude: patterns(excludeText) }),
    [options, includeText, excludeText],
  );

  const applyPrefs = useCallback((o: DiffOptions) => {
    setOptions({ ...DEFAULT_OPTIONS, ...o });
    setIncludeText(o.include.join(", "));
    setExcludeText(o.exclude.join(", "));
  }, []);

  // Pre-selection: the sidebar's 与…对比结构 sets the source; otherwise the pair used last.
  useEffect(() => {
    let cancelled = false;
    void (async () => {
      const last = await diffApi.prefsGet(null).catch(() => null);
      if (cancelled) return;
      if (tab.preset && (tab.presetForced || !last)) {
        setSource(tab.preset);
        if (tab.presetTarget) {
          setTarget(tab.presetTarget);
          runAfterPreset.current = !!tab.presetRun;
        } else if (last && sameSide(last.source, tab.preset)) {
          setTarget(last.target);
          applyPrefs(last.options);
        }
      } else if (last) {
        setSource(last.source);
        setTarget(last.target);
        applyPrefs(last.options);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [tab.presetNonce, tab.preset, tab.presetTarget, tab.presetRun, tab.presetForced, applyPrefs]);

  // A pair compared before brings back its options.
  const pairKey = source && target ? prefsKey(source, target) : null;
  useEffect(() => {
    if (!pairKey) return;
    let cancelled = false;
    void diffApi
      .prefsGet(pairKey)
      .then((p) => {
        if (!cancelled && p) applyPrefs(p.options);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [pairKey, applyPrefs]);

  useEffect(() => {
    patchTab(tab.id, { busy: !!busy, status: busy ? { text: busy } : result ? { text: summaryText(result), tone: "muted" } : null });
  }, [busy, result, tab.id, patchTab]);

  useEffect(() => {
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(null), 2500);
    return () => window.clearTimeout(t);
  }, [notice]);

  const sourceKind = sideKind(source, configs, snapshots);
  const targetKind = sideKind(target, configs, snapshots);
  const kindMismatch = !!sourceKind && !!targetKind && sourceKind !== targetKind;
  const canCompare = sideReady(source) && sideReady(target) && !kindMismatch && !busy;
  // Restoring: a snapshot as the source, a live database as the target.
  const restoring = !!source?.snapshot && isLive(target);
  const restoreSnap = restoring ? snapshots.find((m) => m.id === source?.snapshot) : undefined;
  // The pickers moved on since the last comparison: what is shown is for the old pair, so no script from it.
  const swapped = !!compared && !(sameSide(source, compared.source) && sameSide(target, compared.target));
  // Or one of the connections was pointed at another database.
  const moved = useMoved(result?.id, diffApi.moved);
  const stale = swapped || (!!compared && moved);

  const compare = async () => {
    if (!source || !target || !canCompare) return;
    const opts = fullOptions();
    const file = source.sqlFile ?? target.sqlFile;
    const id = file ? crypto.randomUUID() : null;
    setRunId(id);
    setBusy(file ? tr("schemaDiff.runningTemporaryDatabaseReadingSchem", { fileName: basename(file.path) }) : tr("schemaDiff.readingSchemaBothSides"));
    setError(null);
    try {
      const r = await diffApi.compare(source, target, opts, [], id);
      setResult(r);
      setCompared({ source, target });
      setChecked(new Set(defaultSelection(r.objects)));
      setRenames([]);
      setRenameNames([]);
      setExpanded(new Set());
      setScript(null);
      setSync(null);
      setMode("list");
      void diffApi.prefsSave(prefsKey(source, target), { source, target, options: opts }).catch(() => {});
    } catch (e) {
      setError(toDbError(e));
    } finally {
      setBusy(null);
      setRunId(null);
    }
  };

  // The snapshot list's 对比 / 恢复: compare as soon as both sides are in place.
  useEffect(() => {
    if (runAfterPreset.current && canCompare) {
      runAfterPreset.current = false;
      void compare();
    }
  });

  const stop = () => {
    if (runId) void diffApi.cancel(runId);
  };

  // Picking a connection of another kind clears the other side: only the same kind can be compared.
  const kindOf = (x: Side | null) => sideKind(x, configs, snapshots);
  const pickSource = (x: Side | null) => {
    setSource(x);
    if (x && target && kindOf(x) !== kindOf(target)) setTarget(null);
  };
  const pickTarget = (x: Side | null) => {
    setTarget(x);
    if (x && source && kindOf(x) !== kindOf(source)) setSource(null);
  };

  const swap = () => {
    setSource(target);
    setTarget(source);
  };

  /** Marks / unmarks a column rename and compares the kept snapshots again. */
  const updateRenames = async (next: ColumnRename[]) => {
    if (!result) return;
    setRenames(next);
    try {
      const r = await diffApi.refresh(result.id, fullOptions(), next);
      setResult(r);
      setChecked((c) => {
        const n = new Set(c);
        for (const x of next) n.add(`table:${x.table}`);
        return n;
      });
    } catch (e) {
      setError(toDbError(e));
    }
  };

  const markRename = (table: string, from: string, to: string) =>
    void updateRenames([...renames.filter((r) => !(r.table === table && (r.from === from || r.to === to))), { table, from, to }]);
  const unmarkRename = (table: string, from: string) => void updateRenames(renames.filter((r) => !(r.table === table && r.from === from)));

  const selection = () => ({ objects: [...checked], renames, renameNames });

  const buildScript = async () => {
    if (!result || stale) return;
    setBusy(tr("schemaDiff.generatingSyncScriptCheckingTargets"));
    setError(null);
    try {
      setScript(await diffApi.script(result.id, selection()));
      setMode("script");
    } catch (e) {
      setError(toDbError(e));
    } finally {
      setBusy(null);
    }
  };

  const execute = async () => {
    if (!result || !script || !compared || stale || !isLive(compared.target)) return;
    const t = compared.target;
    const where = sideLabel(connName(t.connId), t);
    const auto = await api.settingsGet().then((x) => x.settings.autoSnapshot, () => false);
    const restoreText =
      (compared.source.snapshot
        ? tr("schemaDiff.restoresSchemaSnapshotOnlySchema", { snapshot: snapName(compared.source.snapshot) ?? "" })
        : "") + (auto ? tr("schemaDiff.targetsCurrentSchemaSavedSnapshot") : "");
    const name = await diffApi.confirmName(t).catch(() => null);
    const stepwise = script.mode === "stepwise";
    const what = tr("schemaDiff.statements", { statements: script.statements });
    const ok = name
      ? await confirmAction({
          title: tr("schemaDiff.runSyncProductionDatabase"),
          message: tr("schemaDiff.targetConnectionMarkedProductionRuns", { where, what, mysqlNote: stepwise ? tr("schemaDiff.mySQLDDLCommitsAutomaticallySo") : tr("schemaDiff.oneTransaction"), redNote: script.dangerous ? tr("schemaDiff.scriptHasOperationsMarkedRed") : "", restoreText }),
          tone: "prod",
          typeToConfirm: name,
          typeLabel: tr("dataDiff.typeTargetDatabaseName"),
          confirmLabel: tr("common.run"),
        })
      : await confirmAction({
          title: tr("schemaDiff.runSyncScript"),
          message: tr("schemaDiff.runs", { where, what, mysqlNote: stepwise ? tr("schemaDiff.mySQLDDLCommitsAutomaticallyStatemen") : tr("schemaDiff.wholeScriptRunsOneTransaction"), redNote: script.dangerous ? tr("schemaDiff.scriptHasOperationsMarkedRed") : "", restoreText }),
          tone: script.dangerous || compared.source.snapshot ? "danger" : "default",
          confirmLabel: tr("common.run"),
        });
    if (!ok) return;
    setBusy(tr("schemaDiff.runningSyncScript"));
    setError(null);
    try {
      const out = await diffApi.apply(result.id, selection(), name);
      if (out.snapshot) notifySnapshotsChanged();
      setSync(out);
      setMode("result");
      refreshAfter(t, [...checked]);
      if (out.after) {
        setResult(out.after);
        setChecked(new Set(defaultSelection(out.after.objects)));
        setRenames([]);
        setRenameNames([]);
        setExpanded(new Set());
      }
    } catch (e) {
      setError(toDbError(e));
    } finally {
      setBusy(null);
    }
  };

  const copyScript = () => {
    if (!script) return;
    void writeText(script.text)
      .then(() => setNotice(tr("dataDiff.syncScriptCopied")))
      .catch((e) => setError(toDbError(e)));
  };

  const saveScript = async () => {
    if (!script || !compared) return;
    const t = compared.target;
    const path = await saveDialog({
      title: tr("dataDiff.saveSyncScript"),
      defaultPath: `sync-${(t.snapshot ? "snapshot" : t.sqlFile ? t.database.replace(/\.sql$/i, "") : (t.schema ?? t.database)) || "target"}.sql`,
      filters: [{ name: "SQL", extensions: ["sql"] }],
    });
    if (!path) return;
    try {
      await api.erExportSave(path, { text: script.text });
      setNotice(tr("explain.saved", { path }));
    } catch (e) {
      setError(toDbError(e));
    }
  };

  const openInQuery = () => {
    if (!script || !compared) return;
    const t = compared.target;
    const conn = isLive(t) ? t.connId : configs.some((c) => c.id === t.connId) ? t.connId : t.sqlFile?.runner ?? undefined;
    useTabs.getState().newQuery({ connId: conn, database: isLive(t) ? t.database : undefined, sql: script.text, from: moved ? UNKNOWN_PLACE : undefined });
  };

  // ---- Rendering --------------------------------------------------------------------------

  return (
    <div className={cn("flex h-full min-h-0 flex-col bg-background", !active && "hidden")}>
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border px-3 py-2">
        <DiffSidePicker label={tr("dataDiff.source")} value={source} onChange={pickSource} other={target} snapshots={snapshots} />
        <Button variant="ghost" size="icon-sm" title={tr("dataDiff.swapSourceTarget")} onClick={swap} disabled={!source && !target}>
          <ArrowLeftRight />
        </Button>
        <DiffSidePicker label={tr("dataDiff.target")} value={target} onChange={pickTarget} other={source} snapshots={snapshots} />
        <div className="ml-auto flex items-center gap-1.5">
          <Button variant={showOptions ? "secondary" : "ghost"} size="sm" onClick={() => setShowOptions((v) => !v)}>
            <SlidersHorizontal />
            {tr("design.options")}</Button>
          {runId ? (
            <Button size="sm" variant="secondary" onClick={stop} title={tr("schemaDiff.stopRunningFileDropTemporary")}>
              <Square />
              {tr("tabs.stop")}</Button>
          ) : (
            <Button size="sm" onClick={() => void compare()} disabled={!canCompare}>
              {busy && mode === "list" ? <Loader2 className="animate-spin" /> : <GitCompareArrows />}
              {result ? tr("dataDiff.compareAgain") : tr("explain.compare")}
            </Button>
          )}
        </div>
      </div>
      {showOptions && (
        <OptionsBar
          options={options}
          setOptions={setOptions}
          includeText={includeText}
          setIncludeText={setIncludeText}
          excludeText={excludeText}
          setExcludeText={setExcludeText}
          postgres={sourceKind === "postgres"}
        />
      )}
      {kindMismatch && (
        <Banner tone="warning">{tr("dataDiff.sourceTargetDifferentKindsDatabase")}</Banner>
      )}
      {restoring && !kindMismatch && (
        <Banner tone="warning">
          <span className="font-medium">
            {tr("schemaDiff.restoreSnapshot", { snapshot: restoreSnap ? tr("schemaDiff.quotedSnapshotWithCreatedAt", { restoreSnap: shownName(restoreSnap), createdAt: formatTime(restoreSnap.createdAt) }) : "" })}</span>
          {tr("schemaDiff.syncingChangesTargetsSchemaBack")}</Banner>
      )}
      {!!target && !isLive(target) && !kindMismatch && (
        <Banner tone="muted">{tr("schemaDiff.targetOnlyViewDifferencesExport", { targetKind: target.snapshot ? tr("schemaDiff.aSchemaSnapshot") : tr("schemaDiff.aSqlFile") })}</Banner>
      )}
      {(source?.sqlFile || target?.sqlFile) && !kindMismatch && !result && !busy && (
        <Banner tone="muted">
          {tr("schemaDiff.sqlFileRunsTemporaryDatabase")}</Banner>
      )}
      {sameSide(source, target) && <Banner tone="muted">{tr("dataDiff.sourceTargetSameDatabaseResult")}</Banner>}
      {error && (
        <Banner tone="error" onClose={() => setError(null)}>
          <span className="font-medium">{error.message}</span>
          {error.hint && <span className="ml-1.5 opacity-80">{error.hint}</span>}
        </Banner>
      )}
      {notice && <Banner tone="success">{notice}</Banner>}
      {swapped && compared && !busy && (
        <Banner tone="warning">
          {tr("schemaDiff.sourceTargetHasChangedBelow", { source: label(compared.source), target: label(compared.target) })}</Banner>
      )}
      {!swapped && stale && !busy && <Banner tone="warning">{tr("dataDiff.connectionChangedCompareAgain")}</Banner>}

      <div className="min-h-0 flex-1">
        {mode === "script" && script && compared ? (
          <ScriptView
            script={script}
            target={label(compared.target)}
            busy={!!busy}
            stale={stale}
            readOnly={!isLive(compared.target)}
            onBack={() => setMode("list")}
            onCopy={copyScript}
            onSave={() => void saveScript()}
            onOpen={openInQuery}
            onRun={() => void execute()}
          />
        ) : mode === "result" && sync && compared ? (
          <ResultView
            sync={sync}
            target={label(compared.target)}
            onBack={() => setMode("list")}
            onDataDiff={isLive(compared.source) && isLive(compared.target) ? () => openDataDiff(compared) : undefined}
          />
        ) : result && compared ? (
          <ResultList
            result={result}
            compared={compared}
            label={label}
            checked={checked}
            setChecked={setChecked}
            renames={renames}
            markRename={markRename}
            unmarkRename={unmarkRename}
            renameNames={renameNames}
            setRenameNames={setRenameNames}
            query={query}
            setQuery={setQuery}
            showSame={showSame}
            setShowSame={setShowSame}
            expanded={expanded}
            setExpanded={setExpanded}
            busy={!!busy}
            stale={stale}
            onScript={() => void buildScript()}
            onDataDiff={isLive(compared.source) && isLive(compared.target) ? () => openDataDiff(compared) : undefined}
          />
        ) : (
          <EmptyState busy={busy} onStop={runId ? stop : undefined} />
        )}
      </div>
    </div>
  );
}

/** 接着对比数据: the data comparison of the same pair. */
function openDataDiff(pair: { source: Side; target: Side }) {
  useTabs.getState().openDataDiff({ source: pair.source, target: pair.target }, true);
}

function summaryText(r: DiffResult): string {
  const c = counts(r.objects);
  const diff = c.onlySource + c.onlyTarget + c.different;
  return tr("schemaDiff.objectsMs", { differences: diff ? tr("schemaDiff.differences", { diff }) : tr("dataDiff.noDifferences"), objectsCount: r.objects.length, elapsedMs: r.elapsedMs });
}

/** After a sync: the sidebar, table tabs, designers and ER diagrams of the target read again. */
function refreshAfter(target: Side, keys: string[]) {
  const conns = useConnections.getState();
  if (conns.status[target.connId]?.state === "connected") void conns.refresh(target.connId, target.database, target.schema);
  const tabs = useTabs.getState();
  for (const k of keys) {
    if (!k.startsWith("table:")) continue;
    void tabs.tableChanged(target.connId, { database: target.database, schema: target.schema, name: k.slice(6) });
  }
  for (const t of tabs.tabs) {
    if (
      t.kind === "design" &&
      t.connId === target.connId &&
      t.table.database === target.database &&
      (t.table.schema ?? null) === (target.schema ?? null) &&
      !isDirty(t.id)
    ) {
      void reloadDesign(t.id);
    }
  }
  notifyHistory();
}

// ---- Pickers and options ----------------------------------------------------------------------

function OptionsBar(props: {
  options: DiffOptions;
  setOptions: (o: DiffOptions) => void;
  includeText: string;
  setIncludeText: (s: string) => void;
  excludeText: string;
  setExcludeText: (s: string) => void;
  postgres: boolean;
}) {
  const { options: o, setOptions } = props;
  const box = (key: keyof DiffOptions, label: string, title?: string) => (
    <label className="inline-flex items-center gap-1.5 text-[12.5px] whitespace-nowrap" title={title}>
      <input type="checkbox" className="size-3.5 accent-primary" checked={o[key] as boolean} onChange={(e) => setOptions({ ...o, [key]: e.target.checked })} />
      {label}
    </label>
  );
  return (
    <div className="flex shrink-0 flex-col gap-2 border-b border-border bg-muted/40 px-3 py-2.5">
      <div className="flex flex-wrap items-center gap-x-4 gap-y-1.5">
        <span className="text-xs text-muted-foreground">{tr("explain.compare")}</span>
        {box("tables", tr("transfer.tablesLabel"))}
        {box("views", tr("schemaDiff.views"))}
        {props.postgres && box("sequences", tr("schemaDiff.sequences"))}
        {props.postgres && box("enums", tr("schemaDiff.enumTypes"))}
        {box("routines", tr("schemaDiff.functionsProceduresTriggers"), tr("schemaDiff.differencesShownButNotSynced"))}
      </div>
      <div className="flex flex-wrap items-center gap-x-4 gap-y-1.5">
        <span className="text-xs text-muted-foreground">{tr("schemaDiff.ignore")}</span>
        {box("ignoreColumnOrder", tr("schemaDiff.columnOrder"))}
        {box("ignoreComments", tr("schemaDiff.comments"))}
        {box("ignoreCharset", tr("schemaDiff.characterSetsCollations"))}
        <span className="text-[11.5px] text-muted-foreground">{tr("schemaDiff.mySQLsCurrentAUTOINCREMENTValue")}</span>
      </div>
      <div className="flex flex-wrap items-center gap-2">
        <span className="text-xs text-muted-foreground">{tr("schemaDiff.only")}</span>
        <Input
          className="h-7 w-[220px] font-mono text-xs"
          placeholder={tr("schemaDiff.eGOrderUser")}
          value={props.includeText}
          spellCheck={false}
          onChange={(e) => props.setIncludeText(e.target.value)}
        />
        <span className="ml-2 text-xs text-muted-foreground">{tr("schemaDiff.exclude")}</span>
        <Input
          className="h-7 w-[220px] font-mono text-xs"
          placeholder={tr("schemaDiff.eGTmpBak")}
          value={props.excludeText}
          spellCheck={false}
          onChange={(e) => props.setExcludeText(e.target.value)}
        />
        <span className="text-[11.5px] text-muted-foreground">{tr("schemaDiff.objectNameWildcardsSeparatedCommas")}</span>
      </div>
    </div>
  );
}


function EmptyState({ busy, onStop }: { busy: string | null; onStop?: () => void }) {
  return (
    <div className="flex h-full flex-col items-center justify-center gap-3 px-8 text-center">
      {busy ? (
        <>
          <Loader2 className="size-5 animate-spin text-muted-foreground" />
          <div className="text-[13px] text-muted-foreground">{busy}</div>
          {onStop && (
            <Button size="sm" variant="secondary" onClick={onStop}>
              <Square />
              {tr("tabs.stop")}</Button>
          )}
        </>
      ) : (
        <>
          <GitCompareArrows className="size-8 text-muted-foreground/60" />
          <div className="text-[14px] font-medium">{tr("schemaDiff.compareSchemasTwoDatabases")}</div>
          <div className="max-w-[460px] text-[12.5px] leading-relaxed text-muted-foreground">
            {tr("schemaDiff.chooseSourceTargetSameKind")}</div>
        </>
      )}
    </div>
  );
}

// ---- The differences ----------------------------------------------------------------------------

function ResultList(props: {
  result: DiffResult;
  compared: { source: Side; target: Side };
  label: (s: Side) => string;
  checked: Set<string>;
  setChecked: (f: (s: Set<string>) => Set<string>) => void;
  renames: ColumnRename[];
  markRename: (table: string, from: string, to: string) => void;
  unmarkRename: (table: string, from: string) => void;
  renameNames: string[];
  setRenameNames: (f: (s: string[]) => string[]) => void;
  query: string;
  setQuery: (s: string) => void;
  showSame: boolean;
  setShowSame: (v: boolean) => void;
  expanded: Set<string>;
  setExpanded: (f: (s: Set<string>) => Set<string>) => void;
  busy: boolean;
  onScript: () => void;
  onDataDiff?: () => void;
  stale: boolean;
}) {
  const { result, checked, setChecked, expanded, setExpanded } = props;
  const groups = useMemo(() => groupObjects(result.objects, props.query), [result.objects, props.query]);
  const c = counts(result.objects);
  const diff = c.onlySource + c.onlyTarget + c.different;
  const picked = result.objects.filter((o) => checked.has(o.key) && o.syncable && o.status !== "same");
  const drops = picked.filter((o) => o.status === "onlyTarget").length;
  const toggle = (key: string, on: boolean) =>
    setChecked((s) => {
      const n = new Set(s);
      if (on) n.add(key);
      else n.delete(key);
      return n;
    });
  const notes = [...result.source.notes.map((n) => tr("schemaDiff.source", { n })), ...result.target.notes.map((n) => tr("schemaDiff.target", { n }))];

  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex shrink-0 flex-wrap items-center gap-3 border-b border-border px-3 py-1.5">
        <div className="min-w-0 text-[12.5px]">
          {diff === 0 ? (
            <span className="inline-flex items-center gap-1.5 font-medium text-success">
              <Check className="size-4" />
              {tr("dataDiff.noDifferences")}</span>
          ) : (
            <span className="font-medium">{tr("schemaDiff.differences", { diff })}</span>
          )}
          <span className="ml-2 text-muted-foreground">
            {tr("schemaDiff.objectsReadMsComparedMs", { objectsCount: result.objects.length, readMs: Math.max(result.source.readMs, result.target.readMs), compareMs: result.compareMs })}</span>
        </div>
        <div className="ml-auto flex items-center gap-2">
          <label className="inline-flex items-center gap-1.5 text-xs text-muted-foreground">
            <input type="checkbox" className="size-3.5 accent-primary" checked={props.showSame} onChange={(e) => props.setShowSame(e.target.checked)} />
            {tr("schemaDiff.showSame", { same: c.same })}</label>
          <div className="relative">
            <Search className="pointer-events-none absolute top-1/2 left-2 size-3.5 -translate-y-1/2 text-muted-foreground" />
            <Input className="h-7 w-[180px] pl-7 text-xs" placeholder={tr("users.searchObjects")} value={props.query} onChange={(e) => props.setQuery(e.target.value)} />
          </div>
        </div>
      </div>
      <div className="min-h-0 flex-1 overflow-auto">
        <div className="grid grid-cols-[auto_1fr_auto_1fr] items-center gap-x-2 border-b border-border px-3 py-1.5 text-[11.5px] text-muted-foreground">
          <span>{tr("dataDiff.source")}</span>
          <span className="truncate text-foreground/80">{props.label(props.compared.source)}</span>
          <span>{tr("dataDiff.toTarget")}</span>
          <span className="truncate text-foreground/80">{props.label(props.compared.target)}</span>
        </div>
        {notes.length > 0 && (
          <div className="border-b border-border px-3 py-1.5 text-[11.5px] text-muted-foreground">
            {notes.map((n) => (
              <div key={n}>{n}</div>
            ))}
          </div>
        )}
        {GROUPS.filter((g) => g.status !== "same" || props.showSame).map((g) => (
          <Group
            key={g.status}
            status={g.status}
            label={g.label}
            hint={g.hint}
            objects={groups[g.status]}
            total={c[g.status]}
            checked={checked}
            toggle={toggle}
            setAll={(on) =>
              setChecked((s) => {
                const n = new Set(s);
                for (const o of groups[g.status]) if (o.syncable) on ? n.add(o.key) : n.delete(o.key);
                return n;
              })
            }
            expanded={expanded}
            toggleExpanded={(k) =>
              setExpanded((s) => {
                const n = new Set(s);
                if (n.has(k)) n.delete(k);
                else n.add(k);
                return n;
              })
            }
            renames={props.renames}
            markRename={props.markRename}
            unmarkRename={props.unmarkRename}
            renameNames={props.renameNames}
            setRenameNames={props.setRenameNames}
          />
        ))}
        {diff === 0 && !props.showSame && (
          <div className="px-3 py-10 text-center text-[12.5px] text-muted-foreground">{tr("schemaDiff.bothSchemasSameCheckShow")}</div>
        )}
      </div>
      <div className="flex shrink-0 items-center gap-3 border-t border-border px-3 py-2">
        <span className="text-[12.5px] text-muted-foreground">
          {tr("schemaDiff.objectsSelected", { pickedCount: picked.length })}{drops > 0 && <span className="ml-1 text-destructive">{tr("schemaDiff.dropped", { drops })}</span>}
        </span>
        {props.onDataDiff ? (
          <Button className="ml-auto" variant="ghost" size="sm" disabled={props.busy || props.stale} onClick={props.onDataDiff} title={tr("schemaDiff.compareRowsTablesSameName")}>
            <Diff />
            {tr("schemaDiff.compareDataNext")}</Button>
        ) : (
          <span className="ml-auto" />
        )}
        <Button size="sm" disabled={picked.length === 0 || props.busy || props.stale} onClick={props.onScript}>
          {props.busy ? <Loader2 className="animate-spin" /> : <Play />}
          {tr("dataDiff.generateSyncScript")}</Button>
      </div>
    </div>
  );
}

function Group(props: {
  status: Status;
  label: string;
  hint: string;
  objects: ObjectDiff[];
  total: number;
  checked: Set<string>;
  toggle: (key: string, on: boolean) => void;
  setAll: (on: boolean) => void;
  expanded: Set<string>;
  toggleExpanded: (key: string) => void;
  renames: ColumnRename[];
  markRename: (table: string, from: string, to: string) => void;
  unmarkRename: (table: string, from: string) => void;
  renameNames: string[];
  setRenameNames: (f: (s: string[]) => string[]) => void;
}) {
  const [open, setOpen] = useState(true);
  const syncable = props.objects.filter((o) => o.syncable);
  const all = syncable.length > 0 && syncable.every((o) => props.checked.has(o.key));
  const some = syncable.some((o) => props.checked.has(o.key));
  const ref = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (ref.current) ref.current.indeterminate = some && !all;
  }, [some, all]);
  if (props.total === 0) return null;
  const tone =
    props.status === "onlySource" ? "text-success" : props.status === "onlyTarget" ? "text-destructive" : props.status === "different" ? "text-warning" : "text-muted-foreground";
  return (
    <section className="border-b border-border">
      <div className="sticky top-0 z-[1] flex items-center gap-2 bg-background/95 px-3 py-1.5 backdrop-blur">
        {props.status !== "same" && (
          <input ref={ref} type="checkbox" className="size-3.5 accent-primary" checked={all} disabled={!syncable.length} onChange={(e) => props.setAll(e.target.checked)} aria-label={tr("schemaDiff.selectAll", { label: props.label })} />
        )}
        <button className="flex items-center gap-1 text-[12.5px] font-semibold" onClick={() => setOpen((v) => !v)}>
          {open ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />}
          <span className={tone}>{props.label}</span>
          <span className="font-normal text-muted-foreground">
            {props.objects.length}
            {props.objects.length !== props.total && ` / ${props.total}`}
          </span>
        </button>
        {props.hint && <span className="text-[11.5px] text-muted-foreground">{props.hint}</span>}
      </div>
      {open &&
        props.objects.map((o) => (
          <ObjectRow
            key={o.key}
            o={o}
            checked={props.checked.has(o.key)}
            toggle={(on) => props.toggle(o.key, on)}
            open={props.expanded.has(o.key)}
            toggleOpen={() => props.toggleExpanded(o.key)}
            renames={props.renames.filter((r) => r.table === o.name)}
            markRename={props.markRename}
            unmarkRename={props.unmarkRename}
            renameNames={props.renameNames.includes(o.name)}
            setRenameNames={(on) => props.setRenameNames((s) => (on ? [...s.filter((x) => x !== o.name), o.name] : s.filter((x) => x !== o.name)))}
          />
        ))}
    </section>
  );
}

function rowSummary(o: ObjectDiff): string {
  if (o.status === "same") return o.nameOnly.length ? tr("schemaDiff.onlyNameDiffers", { nameOnlyCount: o.nameOnly.length }) : "";
  if (o.status === "onlySource") return tr("schemaDiff.createdTarget");
  if (o.status === "onlyTarget") return o.changes[0]?.text ?? tr("schemaDiff.droppedTarget");
  if (o.changes.length === 1) return o.changes[0].text;
  return tr("schemaDiff.changescountText", { changesCount: o.changes.length, text: o.changes[0]?.text ?? "" });
}

function ObjectRow(props: {
  o: ObjectDiff;
  checked: boolean;
  toggle: (on: boolean) => void;
  open: boolean;
  toggleOpen: () => void;
  renames: ColumnRename[];
  markRename: (table: string, from: string, to: string) => void;
  unmarkRename: (table: string, from: string) => void;
  renameNames: boolean;
  setRenameNames: (on: boolean) => void;
}) {
  const { o } = props;
  const danger = o.changes.some((c) => c.danger);
  return (
    <div className={cn("border-t border-border/60", props.open && "bg-muted/30")}>
      <div className="flex h-8 items-center gap-2 px-3 hover:bg-hover/60" onClick={props.toggleOpen}>
        <span onClick={(e) => e.stopPropagation()} className="flex w-3.5 justify-center">
          {o.syncable && o.status !== "same" && (
            <input type="checkbox" className="size-3.5 accent-primary" checked={props.checked} onChange={(e) => props.toggle(e.target.checked)} aria-label={tr("dataDiff.sync", { name: o.name })} />
          )}
        </span>
        {props.open ? <ChevronDown className="size-3.5 shrink-0 text-muted-foreground" /> : <ChevronRight className="size-3.5 shrink-0 text-muted-foreground" />}
        <span className="w-[52px] shrink-0 text-[11px] text-muted-foreground">{KIND_LABELS[o.kind]}</span>
        <span className="min-w-0 shrink-0 truncate font-mono text-[12.5px] font-medium">{o.name}</span>
        <span className={cn("min-w-0 truncate text-[12px]", danger ? "text-destructive" : "text-muted-foreground")}>{rowSummary(o)}</span>
        {!o.syncable && o.status !== "same" && <span className="ml-auto shrink-0 rounded bg-muted px-1.5 py-px text-[10.5px] text-muted-foreground">{tr("schemaDiff.differencesOnly")}</span>}
        {props.renames.length > 0 && <span className="ml-auto shrink-0 rounded bg-primary/10 px-1.5 py-px text-[10.5px] text-primary">{tr("schemaDiff.renames", { renamesCount: props.renames.length })}</span>}
      </div>
      {props.open && <ObjectDetail {...props} />}
    </div>
  );
}

function ObjectDetail(props: {
  o: ObjectDiff;
  renames: ColumnRename[];
  markRename: (table: string, from: string, to: string) => void;
  unmarkRename: (table: string, from: string) => void;
  renameNames: boolean;
  setRenameNames: (on: boolean) => void;
}) {
  const { o } = props;
  const renamable = o.kind === "table" && o.status === "different" && (o.droppedColumns.length > 0 || props.renames.length > 0);
  return (
    <div className="flex flex-col gap-3 px-3 pt-1 pb-3 pl-[52px]">
      {o.changes.length > 0 && (
        <ul className="flex flex-col gap-0.5 text-[12.5px]">
          {o.changes.map((c, i) => (
            <li key={i} className={cn("selectable flex items-start gap-1.5", c.danger && "text-destructive")}>
              {c.danger ? <AlertTriangle className="mt-[3px] size-3 shrink-0" /> : <span className="mt-[7px] size-1 shrink-0 rounded-full bg-muted-foreground/60" />}
              {c.text}
            </li>
          ))}
        </ul>
      )}
      {o.nameOnly.length > 0 && (
        <div className="flex flex-col gap-1 text-[12.5px]">
          {o.nameOnly.map((n, i) => (
            <div key={i} className="selectable text-muted-foreground">
              {trx("schemaDiff.hasSameDefinitionSourceOnly", { what: n.what, target: <span className="font-mono text-foreground">{n.target}</span>, source: <span className="font-mono text-foreground">{n.source}</span> })}</div>
          ))}
          {o.syncable && (
            <label className="inline-flex items-center gap-1.5 text-[12px]">
              <input type="checkbox" className="size-3.5 accent-primary" checked={props.renameNames} onChange={(e) => props.setRenameNames(e.target.checked)} />
              {tr("schemaDiff.renameSourcesNameWhenSyncing")}</label>
          )}
        </div>
      )}
      {renamable && <RenameEditor o={o} renames={props.renames} mark={props.markRename} unmark={props.unmarkRename} />}
      {o.notes.length > 0 && (
        <div className="flex flex-col gap-0.5 text-[11.5px] text-muted-foreground">
          {o.notes.map((n, i) => (
            <div key={i}>{tr("schemaDiff.note", { n })}</div>
          ))}
        </div>
      )}
      <DdlDiff source={o.sourceDdl} target={o.targetDdl} />
    </div>
  );
}

/** Columns only in the target can be marked as renamed from a column only in the source. */
function RenameEditor({ o, renames, mark, unmark }: { o: ObjectDiff; renames: ColumnRename[]; mark: (t: string, from: string, to: string) => void; unmark: (t: string, from: string) => void }) {
  const hints = o.renameHints.filter((h) => !renames.some((r) => r.from === h.from));
  return (
    <div className="flex flex-col gap-1.5 rounded-md border border-border bg-background px-2.5 py-2 text-[12.5px]">
      <div className="text-[11.5px] text-muted-foreground">
        {tr("schemaDiff.columnsOnlyTargetDroppedWhen")}</div>
      {renames.map((r) => (
        <div key={r.from} className="flex items-center gap-2">
          <span className="font-mono">{r.from}</span>
          <span className="text-muted-foreground">{tr("schemaDiff.renamed")}</span>
          <span className="font-mono">{r.to}</span>
          <Button variant="ghost" size="sm" onClick={() => unmark(o.name, r.from)}>
            <Undo2 />
            {tr("users.undo")}</Button>
        </div>
      ))}
      {hints.map((h) => (
        <div key={h.from} className="flex items-center gap-2">
          <span className="text-muted-foreground">{tr("schemaDiff.possiblyRenamed")}</span>
          <span className="font-mono">{h.from}</span>
          <span className="text-muted-foreground">→</span>
          <span className="font-mono">{h.to}</span>
          <Button variant="secondary" size="sm" onClick={() => mark(o.name, h.from, h.to)}>
            {tr("schemaDiff.markRename")}</Button>
        </div>
      ))}
      {o.droppedColumns.length > 0 && o.addedColumns.length > 0 && (
        <ManualRename o={o} mark={mark} />
      )}
    </div>
  );
}

function ManualRename({ o, mark }: { o: ObjectDiff; mark: (t: string, from: string, to: string) => void }) {
  const [from, setFrom] = useState(o.droppedColumns[0] ?? "");
  const [to, setTo] = useState(o.addedColumns[0] ?? "");
  return (
    <div className="flex flex-wrap items-center gap-2">
      <span className="text-muted-foreground">{tr("schemaDiff.targetColumn")}</span>
      <select className={cn(selectClass, "h-6 font-mono text-xs")} value={from} onChange={(e) => setFrom(e.target.value)} aria-label={tr("schemaDiff.targetColumn")}>
        {o.droppedColumns.map((c) => (
          <option key={c}>{c}</option>
        ))}
      </select>
      <span className="text-muted-foreground">{tr("schemaDiff.renamedSourceColumn")}</span>
      <select className={cn(selectClass, "h-6 font-mono text-xs")} value={to} onChange={(e) => setTo(e.target.value)} aria-label={tr("schemaDiff.sourceColumn")}>
        {o.addedColumns.map((c) => (
          <option key={c}>{c}</option>
        ))}
      </select>
      <Button variant="secondary" size="sm" disabled={!from || !to} onClick={() => mark(o.name, from, to)}>
        {tr("schemaDiff.markRename")}</Button>
    </div>
  );
}

/** Source and target DDL side by side; lines that differ are tinted. */
function DdlDiff({ source, target }: { source: string | null; target: string | null }) {
  const rows = useMemo(() => lineDiff(source ?? "", target ?? ""), [source, target]);
  if (!source && !target) return null;
  const cell = (text: string | null, tint: string | null) => (
    <div className={cn("min-h-[18px] px-2 font-mono text-[11.5px] leading-[18px] whitespace-pre", tint)}>{text ?? ""}</div>
  );
  return (
    <div className="overflow-hidden rounded-md border border-border">
      <div className="grid grid-cols-2 border-b border-border bg-muted text-[11px] text-muted-foreground">
        <div className="border-r border-border px-2 py-1">{tr("schemaDiff.sourceSourcetext", { sourceText: source ? "" : tr("schemaDiff.none") })}</div>
        <div className="px-2 py-1">{tr("schemaDiff.targetTargettext", { targetText: target ? "" : tr("schemaDiff.none") })}</div>
      </div>
      {/* One vertical scroller; each side scrolls sideways on its own so long lines never run into the other side. */}
      <div className="selectable max-h-[360px] overflow-y-auto">
        <div className="grid grid-cols-2">
          <div className="min-w-0 overflow-x-auto overflow-y-hidden border-r border-border">
            <div className="w-max min-w-full pb-3">
              {rows.map((r, i) => (
                <div key={i}>{cell(r.left, r.kind === "same" || r.left === null ? null : "bg-success/12")}</div>
              ))}
            </div>
          </div>
          <div className="min-w-0 overflow-x-auto overflow-y-hidden">
            <div className="w-max min-w-full pb-3">
              {rows.map((r, i) => (
                <div key={i}>{cell(r.right, r.kind === "same" || r.right === null ? null : "bg-destructive/12")}</div>
              ))}
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}

// ---- The script ---------------------------------------------------------------------------------

function ScriptView(props: {
  script: Script;
  target: string;
  busy: boolean;
  onBack: () => void;
  onCopy: () => void;
  onSave: () => void;
  onOpen: () => void;
  onRun: () => void;
  stale: boolean;
  /** The target is a snapshot or a file: read and save only. */
  readOnly: boolean;
}) {
  const { script } = props;
  const blocked = script.errors.length > 0 || script.statements === 0;
  let phase: number | null = null;
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border px-3 py-1.5">
        <Button variant="ghost" size="sm" onClick={props.onBack}>
          <ArrowLeft />
          {tr("dataDiff.comparisonResults")}</Button>
        <span className="text-[12.5px] font-medium">{tr("dataDiff.syncScript")}</span>
        <span className="text-[12px] text-muted-foreground">
          {tr("schemaDiff.statementsTarget", { statements: script.statements, howRun: script.mode === "stepwise" ? tr("schemaDiff.oneTime") : tr("schemaDiff.oneTransactionLabel"), target: props.target })}
        </span>
        <div className="ml-auto flex items-center gap-1">
          <Button variant="ghost" size="sm" onClick={props.onCopy}>
            <Copy />
            {tr("common.copy")}</Button>
          <Button variant="ghost" size="sm" onClick={props.onSave}>
            <FileDown />
            {tr("dataDiff.saveSql")}</Button>
          <Button variant="ghost" size="sm" onClick={props.onOpen}>
            <SquareTerminal />
            {tr("dataDiff.openQueryTab")}</Button>
          <Button
            size="sm"
            variant={script.dangerous ? "destructive" : "default"}
            disabled={blocked || props.busy || props.stale || props.readOnly}
            title={props.readOnly ? tr("schemaDiff.targetSchemaSnapshotSqlFile") : undefined}
            onClick={props.onRun}
          >
            {props.busy ? <Loader2 className="animate-spin" /> : <Play />}
            {tr("dataDiff.run")}</Button>
        </div>
      </div>
      <div className="min-h-0 flex-1 overflow-auto px-3 py-2.5">
        {script.errors.length > 0 && (
          <Callout tone="error" title={tr("schemaDiff.theseProblemsMustHandledFirst")}>
            {script.errors.map((e, i) => (
              <div key={i}>{e}</div>
            ))}
          </Callout>
        )}
        {script.mode === "stepwise" && script.statements > 0 && (
          <Callout tone="warning" title={tr("schemaDiff.mySQLDDLCantRolledBack")}>
            {tr("schemaDiff.eachDDLStatementCommitsAutomatically")}</Callout>
        )}
        {script.notes
          .filter((n) => !n.startsWith("MySQL"))
          .map((n, i) => (
            <div key={i} className="mb-1.5 text-[12px] text-muted-foreground">
              {n}
            </div>
          ))}
        {script.checks.map((c) => (
          <Callout key={c.table} tone={c.results.some((r) => !r.error && r.count > 0) ? "error" : "warning"} title={tr("schemaDiff.dataTable", { table: c.table })}>
            {c.results.map((r, i) => (
              <div key={i}>
                {tr("schemaDiff.subjectColonCheck", { subject: r.subject, result: r.error ? tr("schemaDiff.checkDidntRun", { error: r.error }) : tr("schemaDiff.rows", { count: formatCount(r.count), problem: r.problem }) })}
              </div>
            ))}
          </Callout>
        ))}
        {script.statements === 0 && script.errors.length === 0 && (
          <div className="py-10 text-center text-[12.5px] text-muted-foreground">{tr("schemaDiff.selectedObjectsNeedNoChanges")}</div>
        )}
        <div className="flex flex-col">
          {script.lines.map((l, i) => {
            const header = l.phase !== null && l.phase !== phase ? l.phase : null;
            if (l.phase !== null) phase = l.phase;
            return (
              <div key={i}>
                {header !== null && <div className="mt-3 mb-1 text-[11.5px] font-medium text-muted-foreground">{`${header}. ${phases()[header]}`}</div>}
                <div
                  className={cn(
                    "selectable border-l-2 py-0.5 pl-2",
                    l.danger ? "border-destructive bg-destructive/8" : "border-transparent",
                    l.kind !== "ddl" && "text-muted-foreground",
                  )}
                >
                  {l.danger && (
                    <div className="flex items-center gap-1 text-[11.5px] font-medium text-destructive">
                      <AlertTriangle className="size-3" />
                      {l.danger}
                    </div>
                  )}
                  <pre className="font-mono text-[11.5px] leading-[17px] break-all whitespace-pre-wrap">
                    {l.sql}
                    {l.kind === "ddl" && !l.sql.startsWith("--") ? ";" : ""}
                  </pre>
                  {l.note && <div className="text-[11px] text-muted-foreground">{l.note}</div>}
                </div>
              </div>
            );
          })}
        </div>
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

// ---- After running --------------------------------------------------------------------------

const STEP_LABELS = { get done() { return tr("users.done"); }, get failed() { return tr("users.failed"); }, get notRun() { return tr("conn.notRun"); }, get rolledBack() { return tr("layout.rolledBack"); } } as const;

function ResultView({ sync, target, onBack, onDataDiff }: { sync: SyncOutcome; target: string; onBack: () => void; onDataDiff?: () => void }) {
  const { outcome, after } = sync;
  const ran = outcome.steps.filter((s) => s.status === "done").length;
  const left = after ? after.objects.filter((o) => o.status !== "same") : [];
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex shrink-0 items-center gap-2 border-b border-border px-3 py-1.5">
        <Button variant="ghost" size="sm" onClick={onBack}>
          <ArrowLeft />
          {tr("dataDiff.comparisonResults")}</Button>
        <span className="text-[12.5px] font-medium">{tr("schemaDiff.runResults")}</span>
        <span className="text-[12px] text-muted-foreground">{tr("dataDiff.targetTarget", { target })}</span>
        {onDataDiff && (
          <Button className="ml-auto" variant="ghost" size="sm" onClick={onDataDiff} title={tr("schemaDiff.compareRowsTablesSameName")}>
            <Diff />
            {tr("schemaDiff.compareDataNext")}</Button>
        )}
      </div>
      <div className="min-h-0 flex-1 overflow-auto px-4 py-3">
        {outcome.ok ? (
          <div className="mb-3 flex items-center gap-2 text-[14px] font-medium text-success">
            <Check className="size-5" />
            {tr("schemaDiff.syncDoneRanStatementsMs", { ran, elapsedMs: Math.round(outcome.elapsedMs) })}</div>
        ) : (
          <div className="mb-3 rounded-md border border-destructive/40 bg-destructive/8 px-3 py-2 text-[12.5px]">
            <div className="flex items-center gap-1.5 font-medium text-destructive">
              <AlertTriangle className="size-4" />
              {tr("schemaDiff.runFailed", { rollbackNote: outcome.rolledBack ? tr("schemaDiff.everythingRolledBackTargetUnchanged") : tr("schemaDiff.ranCantUndone1Failed", { ran }) })}
            </div>
            {outcome.error && (
              <div className="selectable mt-1 text-foreground/85">
                {outcome.error.message}
                {outcome.error.hint && <div className="text-muted-foreground">{outcome.error.hint}</div>}
              </div>
            )}
          </div>
        )}
        {sync.snapshot && (
          <div className="mb-3 text-[12.5px] text-muted-foreground">
            {tr("schemaDiff.targetsSchemaSnapshotWasSaved", { createdAt: formatTime(sync.snapshot.createdAt) })}</div>
        )}
        {sync.snapshotError && <div className="mb-3 text-[12.5px] text-warning">{sync.snapshotError}</div>}
        <div className="mb-4">
          {after ? (
            left.length === 0 ? (
              <div className="flex items-center gap-2 rounded-md bg-success/10 px-3 py-2 text-[13px] font-medium text-success">
                <Check className="size-4" />
                {tr("dataDiff.comparedAgainNoDifferences")}</div>
            ) : (
              <div className="rounded-md border border-border px-3 py-2 text-[12.5px]">
                <div className="mb-1 font-medium">{tr("schemaDiff.comparedAgainDifferencesRemain", { leftCount: left.length })}</div>
                {left.map((o) => (
                  <div key={o.key} className="selectable text-muted-foreground">
                    {trx("schemaDiff.kindNameColonObject", { KIND_LABELS: KIND_LABELS[o.kind], name: <span className="font-mono text-foreground">{o.name}</span>, o: rowSummary(o) })}
                  </div>
                ))}
              </div>
            )
          ) : (
            sync.afterError && <div className="text-[12.5px] text-destructive">{tr("dataDiff.compareAgainFailed", { afterError: sync.afterError })}</div>
          )}
        </div>
        <div className="text-[11.5px] font-medium text-muted-foreground">{tr("schemaDiff.statementsHeader")}</div>
        <div className="mt-1 flex flex-col">
          {outcome.steps.map((s, i) => (
            <div key={i} className="flex items-start gap-2 border-t border-border/60 py-1">
              <span
                className={cn(
                  "flex w-[56px] shrink-0 items-center gap-1 text-[11.5px]",
                  s.status === "done" && "text-success",
                  s.status === "failed" && "text-destructive",
                  s.status === "notRun" && "text-muted-foreground",
                  s.status === "rolledBack" && "text-warning",
                )}
              >
                {s.status === "done" ? <Check className="size-3" /> : s.status === "failed" ? <X className="size-3" /> : s.status === "rolledBack" ? <RotateCcw className="size-3" /> : <CircleDashed className="size-3" />}
                {STEP_LABELS[s.status]}
              </span>
              <pre className="selectable min-w-0 flex-1 font-mono text-[11.5px] leading-[17px] break-all whitespace-pre-wrap">{s.sql}</pre>
              {s.status !== "notRun" && <span className="shrink-0 text-[11px] text-muted-foreground">{Math.round(s.elapsedMs)} ms</span>}
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}
