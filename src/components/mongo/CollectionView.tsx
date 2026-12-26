import { Braces, ChevronLeft, ChevronRight, Download, Eye, Loader2, Lock, RefreshCw, Search, Upload } from "lucide-react";
import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";

import { ChartToggle, LazyChart, markChartOpen } from "@/components/chart/lazy";
import { ErrorPanel } from "@/components/tabs/ErrorPanel";
import { Button } from "@/components/ui/button";
import { NAME, ProdBadge, TbAlt, TbGroup, TbHide, Toolbar } from "@/components/ui/toolbar";
import { api, toDbError } from "@/lib/api";
import type { ChartState } from "@/lib/chart/data";
import { normStatement, setTabChart, useChartState } from "@/lib/chartState";
import { insertIntoTab, registerChartToggle, registerTabActions, SHORTCUT_LABELS } from "@/lib/commands";
import type { DbError, DocSource, SortSpec } from "@/lib/types";
import { cn, formatCount, formatMs } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { blockedWhy, type CollectionTab, mongoFindText, PAGE_SIZES, stuck, useTabs } from "@/stores/tabs";
import { useTransfers } from "@/stores/transfers";

import { DocsJson, type DocsMode, DocsTable, useDocGrid } from "./DocsView";
import { tr } from "@/i18n";

// Editing in place (grid, store, editors): loaded the first time editable documents show.
const EditableDocs = lazy(() => import("./edit/EditableDocs").then((m) => ({ default: m.EditableDocs })));
const DocEditToolbar = lazy(() => import("./edit/EditableDocs").then((m) => ({ default: m.DocEditToolbar })));

interface Query {
  filter: string;
  sort: string;
  projection: string;
}

const EMPTY_QUERY: Query = { filter: "", sort: "", projection: "" };
const NO_DOCS: string[] = [];

/** One collection (or view): filter / sort / projection, paging, table or JSON, edit. */
export function CollectionView({ tab }: { tab: CollectionTab }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const prod = cfg?.environment === "prod";
  const { session, patchTab } = useTabs.getState();

  // 1.17.0: opened from 在库里查找 with the filter that found the documents.
  const opening = useMemo<Query>(() => (tab.openFilter ? { ...EMPTY_QUERY, filter: tab.openFilter } : EMPTY_QUERY), []); // eslint-disable-line react-hooks/exhaustive-deps
  const [draft, setDraft] = useState<Query>(opening);
  const [applied, setApplied] = useState<Query>(opening);
  const [page, setPage] = useState(0);
  const [pageSize, setPageSize] = useState(100);
  const [mode, setMode] = useState<DocsMode>("table");
  const [docs, setDocs] = useState<string[]>(NO_DOCS);
  const [hasMore, setHasMore] = useState(false);
  const [elapsed, setElapsed] = useState(0);
  const [total, setTotal] = useState<number | null>(null);
  const [loading, setLoading] = useState(false);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState<DbError | null>(null);
  /** Why this page cannot be edited (a computed projection). */
  const [pageReadOnly, setPageReadOnly] = useState<string | null>(null);
  const seq = useRef(0);

  const blocked = blockedWhy(tab, useConnections((s) => s.places[tab.connId]));
  const docsRef = useRef(docs);
  docsRef.current = docs;
  const grid = useDocGrid(docs, elapsed, hasMore);
  const from = page * pageSize;

  // Table / JSON / chart of the page's documents.
  const [chart, setChart] = useChartState(tab.id, "t", null);
  const chartOn = chart.show && loaded && !error;
  const toggleChart = useCallback(() => {
    if (!chart.show) markChartOpen();
    setChart({ ...chart, show: !chart.show });
  }, [chart, setChart]);
  useEffect(() => registerChartToggle(tab.id, toggleChart), [tab.id, toggleChart]);

  const load = useCallback(
    async (q: Query, p: number, size: number, withCount: boolean) => {
      // Pages never mix two places; 刷新 on the line above starts over.
      if (stuck(tab.id)) return;
      const my = ++seq.current;
      setLoading(true);
      setError(null);
      patchTab(tab.id, { busy: true, status: { text: tr("common.loading") } });
      try {
        const r = await session(
          tab.id,
          (sid) =>
            api.mongoFind(sid, {
              database: tab.database,
              collection: tab.collection,
              filter: q.filter || null,
              sort: q.sort || null,
              projection: q.projection || null,
              skip: p * size,
              limit: size,
            }),
          { retryRead: true },
        );
        if (my !== seq.current) return;
        setDocs(r.docs);
        setHasMore(r.hasMore);
        setElapsed(r.elapsedMs);
        setLoaded(true);
        setPageReadOnly(r.readOnly ?? null);
        if (withCount) {
          setTotal(null);
          void session(tab.id, (sid) => api.mongoCount(sid, tab.database, tab.collection, q.filter || null), {
            retryRead: true,
          })
            .then((n) => my === seq.current && setTotal(n))
            .catch(() => {});
        }
      } catch (e) {
        if (my !== seq.current) return;
        const err = toDbError(e);
        // Changed while it was read: what is here stays to look at, the line above says so.
        if (err.code === "CONNECTION_CHANGED" && docsRef.current.length > 0) return patchTab(tab.id, { busy: false });
        setError(err);
        setLoaded(true);
      } finally {
        if (my === seq.current) setLoading(false);
      }
    },
    [session, patchTab, tab.id, tab.database, tab.collection],
  );

  // After a save: documents came or went, or no longer match the filter.
  const recount = useCallback(() => {
    const my = seq.current;
    void session(tab.id, (sid) => api.mongoCount(sid, tab.database, tab.collection, applied.filter || null), { retryRead: true })
      .then((n) => my === seq.current && setTotal(n))
      .catch(() => {});
  }, [session, tab.id, tab.database, tab.collection, applied.filter]);
  const recountRef = useRef(recount);
  recountRef.current = recount;

  // First page on open.
  useEffect(() => {
    void load(opening, 0, pageSize, true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  // Opened again from 在库里查找 with another (or the same) filter.
  const seenSeq = useRef(tab.openFilterSeq ?? 0);
  useEffect(() => {
    if ((tab.openFilterSeq ?? 0) === seenSeq.current) return;
    seenSeq.current = tab.openFilterSeq ?? 0;
    const q = { ...EMPTY_QUERY, filter: tab.openFilter ?? "" };
    setDraft(q);
    applyRef.current(q);
  }, [tab.openFilterSeq, tab.openFilter]);

  // Status bar line.
  useEffect(() => {
    if (loading) return;
    if (error) {
      patchTab(tab.id, { busy: false, status: { text: error.message, tone: "error" } });
      return;
    }
    const parts = [docs.length ? tr("mongo.docRange", { from: formatCount(from + 1), to: formatCount(from + docs.length) }) : tr("mongo.noDocuments")];
    if (total !== null) parts.push(tr("mongo.totalOf", { total: formatCount(total) }));
    parts.push(formatMs(elapsed));
    patchTab(tab.id, { busy: false, status: { text: parts.join(" · ") } });
  }, [loading, error, docs, total, elapsed, from, patchTab, tab.id]);

  const apply = (q: Query = draft) => {
    if (stuck(tab.id)) return;
    setApplied(q);
    setPage(0);
    void load(q, 0, pageSize, true);
  };
  const applyRef = useRef(apply);
  applyRef.current = apply;

  const reload = (withCount = false) => load(applied, page, pageSize, withCount);

  const sortSpec: SortSpec | null = useMemo(() => {
    const m = /^\s*\{\s*"?([\w.$]+)"?\s*:\s*(-?1)\s*\}\s*$/.exec(applied.sort);
    return m ? { column: m[1], descending: m[2] === "-1" } : null;
  }, [applied.sort]);

  const cycleSort = (column: string) => {
    const name = /^[A-Za-z_$][\w$.]*$/.test(column) ? column : JSON.stringify(column);
    const next =
      sortSpec?.column !== column ? `{ ${name}: 1 }` : !sortSpec.descending ? `{ ${name}: -1 }` : "";
    const q = { ...applied, sort: next };
    setDraft((d) => ({ ...d, sort: next }));
    apply(q);
  };

  // Pending edits stay across pages and reloads (each keeps the document as it was loaded).
  const editable = !tab.readOnly && !pageReadOnly;
  const source = useMemo<DocSource>(() => ({ database: tab.database, collection: tab.collection }), [tab.database, tab.collection]);
  const host = useMemo(
    () => ({ getDocs: () => docsRef.current, setDocs, reload: () => void reloadRef.current(true), recount: () => recountRef.current() }),
    [],
  );

  const lastPage = total !== null ? Math.max(0, Math.ceil(total / pageSize) - 1) : null;

  // Export with the applied filter / sort / projection; import into this collection.
  const exportData = useCallback(
    () =>
      useTransfers.getState().openExport({
        kind: "collection",
        connId: tab.connId,
        database: tab.database,
        collection: tab.collection,
        filter: applied.filter || null,
        sort: applied.sort || null,
        projection: applied.projection || null,
      }),
    [tab.connId, tab.database, tab.collection, applied],
  );
  const importData = () =>
    useTransfers.getState().openImport({ connId: tab.connId, database: tab.database, schema: null, table: tab.collection, from: tab.from });
  const reloadRef = useRef(reload);
  reloadRef.current = reload;
  useEffect(
    () => registerTabActions(tab.id, { exportData, refresh: () => void reloadRef.current(true) }),
    [tab.id, exportData],
  );

  return (
    <div className="flex h-full min-h-0 flex-col">
      <Toolbar prod={prod} className="px-3">
        {tab.readOnly ? (
          <Eye className="size-3.5 shrink-0 text-muted-foreground" />
        ) : (
          <Braces className="size-3.5 shrink-0 text-muted-foreground" />
        )}
        <span className={cn(NAME, "text-[13px] font-medium")} title={`${tab.database}.${tab.collection}`} data-tb-keep="">
          {tab.collection}
        </span>
        {tab.readOnly && (
          <span className="shrink-0 rounded bg-muted px-1.5 text-[10.5px] text-muted-foreground">
            <TbAlt full={tr("mongo.viewReadOnly")} short={tr("tabs.readOnlyTitle")} />
          </span>
        )}
        <Button variant="ghost" size="icon-sm" title={tr("sidebar.refresh")} onClick={() => void reload(true)} disabled={loading}>
          {loading ? <Loader2 className="animate-spin" /> : <RefreshCw />}
        </Button>
        <Button variant="ghost" size="icon-sm" title={tr("mongo.export", { export: SHORTCUT_LABELS.export })} onClick={exportData}>
          <Download />
        </Button>
        {!tab.readOnly && (
          <Button variant="ghost" size="icon-sm" blocked={blocked} title={tr("tabs.importDataImport", { import_data: SHORTCUT_LABELS.import_data })} onClick={importData}>
            <Upload />
          </Button>
        )}
        <ChartToggle
          show={chart.show}
          onChange={(show) => setChart({ ...chart, show })}
          extra={{
            options: [
              { value: "table", label: tr("explain.table") },
              { value: "json", label: "JSON" },
            ],
            value: mode,
            onChange: (v) => setMode(v as DocsMode),
          }}
        />
        {editable && loaded && !error && !chartOn && (
          <Suspense fallback={null}>
            <TbGroup>
              <div className="mx-0.5 h-4 w-px bg-border" />
              <DocEditToolbar listKey={tab.id} tabId={tab.id} mode={mode} busy={loading} />
            </TbGroup>
          </Suspense>
        )}
        {!tab.readOnly && pageReadOnly && (
          <span
            className="flex shrink-0 items-center gap-0.5 rounded bg-muted px-1.5 py-px text-[10.5px] text-muted-foreground"
            title={pageReadOnly}
          >
            <Lock className="size-2.5" />
            {tr("tabs.readOnlyTitle")}</span>
        )}

        <div className="ml-auto flex shrink-0 items-center gap-1 text-xs text-muted-foreground">
          {prod && <ProdBadge className="mr-2" />}
          {!editable && (
            <span className="mr-1 tabular-nums group-data-[tb2]/tb:hidden">
              {docs.length > 0 ? `${formatCount(from + 1)}–${formatCount(from + docs.length)}` : "0"}
              {total !== null && ` / ${formatCount(total)}`}
            </span>
          )}
          <Button
            variant="ghost"
            size="icon-sm"
            title={tr("dataDiff.previousPage")}
            disabled={page === 0 || loading}
            onClick={() => {
              setPage(page - 1);
              void load(applied, page - 1, pageSize, false);
            }}
          >
            <ChevronLeft />
          </Button>
          <span className="min-w-14 text-center tabular-nums group-data-[tb1]/tb:min-w-0" title={tr("mongo.page", { page: page + 1 })}>
            <TbHide>{tr("mongo.pagePrefix")}</TbHide>
            {page + 1}
            {lastPage !== null && ` / ${lastPage + 1}`}
            {tr("mongo.pageSuffix") && <TbHide> {tr("mongo.pageSuffix")}</TbHide>}
          </span>
          <Button
            variant="ghost"
            size="icon-sm"
            title={tr("dataDiff.nextPage")}
            disabled={!hasMore || loading}
            onClick={() => {
              setPage(page + 1);
              void load(applied, page + 1, pageSize, false);
            }}
          >
            <ChevronRight />
          </Button>
          <select
            value={pageSize}
            onChange={(e) => {
              const size = Number(e.target.value);
              setPageSize(size);
              setPage(0);
              void load(applied, 0, size, false);
            }}
            className="ml-1 h-6 rounded-md border border-border bg-transparent px-1.5 text-xs text-foreground"
            title={tr("mongo.documentsPerPage")}
          >
            {[50, ...PAGE_SIZES].map((n) => (
              <option key={n} value={n}>
                {tr("mongo.nPage", { n })}</option>
            ))}
          </select>
        </div>
      </Toolbar>

      <form
        className="flex shrink-0 items-center gap-2 border-b border-border px-3 py-1.5"
        onSubmit={(e) => {
          e.preventDefault();
          apply();
        }}
      >
        <QueryInput label={tr("mongo.filter")} value={draft.filter} placeholder='{ status: "paid", total: { $gt: 100 } }' grow={3}
          onChange={(filter) => setDraft({ ...draft, filter })} />
        <QueryInput label={tr("explain.sort")} value={draft.sort} placeholder="{ _id: -1 }" grow={1.4}
          onChange={(sort) => setDraft({ ...draft, sort })} />
        <QueryInput label={tr("mongo.projection")} value={draft.projection} placeholder="{ name: 1, email: 1 }" grow={1.6}
          onChange={(projection) => setDraft({ ...draft, projection })} />
        <Button type="submit" size="sm" disabled={loading} title={tr("mongo.runQuery")}>
          <Search />
          {tr("mongo.query")}</Button>
        {(applied.filter || applied.sort || applied.projection || draft !== applied) && (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            onClick={() => {
              setDraft(EMPTY_QUERY);
              apply(EMPTY_QUERY);
            }}
          >
            {tr("mongo.reset")}</Button>
        )}
      </form>

      <div className="relative min-h-0 flex-1">
        {error ? (
          <ErrorPanel error={error} />
        ) : !loaded ? (
          <div className="flex h-full items-center justify-center text-xs text-muted-foreground">
            <Loader2 className="mr-1.5 size-3.5 animate-spin" /> {tr("sidebar.loading")}</div>
        ) : chartOn ? (
          <LazyChart
            result={grid.result}
            state={chart}
            onChange={setChart}
            exportName={`${tab.collection}-chart`}
            partial={
              hasMore || page > 0
                ? {
                    text: tr("mongo.onlyDocumentsPageCharted", { docsCount: formatCount(docs.length), total: total !== null ? tr("mongo.total", { total: formatCount(total) }) : "" }),
                    onLoadAll: () => chartAllDocs(tab, applied, chart),
                    loadAllLabel: tr("mongo.chartAllDocumentsQuery"),
                    loadAllTitle: tr("mongo.opensNewQueryTabReads"),
                  }
                : null
            }
          />
        ) : editable ? (
          <Suspense fallback={null}>
            <EditableDocs
              listKey={tab.id}
              tabId={tab.id}
              source={source}
              docs={docs}
              parsed={grid.parsed}
              mode={mode}
              rowOffset={from}
              sort={sortSpec}
              onSort={cycleSort}
              host={host}
            />
          </Suspense>
        ) : mode === "table" ? (
          <DocsTable grid={grid} rowOffset={from} sort={sortSpec} onSort={cycleSort} />
        ) : (
          <DocsJson docs={grid.parsed} rowOffset={from} />
        )}
      </div>
    </div>
  );
}

/**
 * A collection page's chart over every document: a query tab with the same filter, sort and
 * projection, already in chart view with the same settings, that loads every document.
 */
function chartAllDocs(tab: CollectionTab, q: Query, chart: ChartState) {
  const text = mongoFindText(tab.collection, q);
  const tabs = useTabs.getState();
  const id = tabs.newQuery({ connId: tab.connId, database: tab.database, from: tab.from });
  if (!id) return;
  setTabChart(id, "r0", { show: true, spec: chart.spec, for: normStatement(text) });
  tabs.patchTab(id, { autoLoadAll: true });
  insertIntoTab(id, text, { run: true });
}

function QueryInput({
  label,
  value,
  placeholder,
  grow,
  onChange,
}: {
  label: string;
  value: string;
  placeholder: string;
  grow: number;
  onChange: (v: string) => void;
}) {
  return (
    <label className="flex min-w-0 items-center gap-1.5" style={{ flex: `${grow} 1 0` }}>
      <span className="shrink-0 text-xs text-muted-foreground">{label}</span>
      <input
        value={value}
        spellCheck={false}
        autoCorrect="off"
        autoCapitalize="off"
        placeholder={placeholder}
        onChange={(e) => onChange(e.target.value)}
        className="h-6 w-full min-w-0 rounded-md border border-input-border bg-input px-2 font-mono text-[11.5px] text-foreground placeholder:text-faint-foreground focus:border-primary focus:ring-[3px] focus:ring-primary/20"
      />
    </label>
  );
}
