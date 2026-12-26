import {
  AlertTriangle,
  Binary,
  Check,
  ChevronLeft,
  ChevronRight,
  Download,
  Eye,
  Filter,
  GitCommitHorizontal,
  Link2,
  Loader2,
  Lock,
  NotebookText,
  Pencil,
  Plus,
  RefreshCw,
  Table2,
  Upload,
  X,
} from "lucide-react";
import { lazy, Suspense, useCallback, useEffect, useState } from "react";

import { ChartToggle, LazyChart, markChartOpen } from "@/components/chart/lazy";
import { TableGrid } from "@/components/grid/TableGrid";
import { saveFailed } from "@/components/grid/noviceDisplay";
import { Button } from "@/components/ui/button";
import { ProdBadge, TbGroup, TbText, Toolbar } from "@/components/ui/toolbar";
import type { ChartState } from "@/lib/chart/data";
import { normStatement, setTabChart, useChartState } from "@/lib/chartState";
import { insertIntoTab, registerChartToggle, SHORTCUT_LABELS, tabActions } from "@/lib/commands";
import { quoteIdent } from "@/lib/sql";
import type { DbKind } from "@/lib/types";
import { editCount } from "@/lib/tableEdit";
import { cn, formatCount } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { blockedWhy, PAGE_SIZES, selectStarSql, type TableTab, txOpen, useTabs } from "@/stores/tabs";
import { useTransfers } from "@/stores/transfers";
import { firstLines } from "@/lib/notes";
import { useNotes } from "@/stores/notes";
import { fkLabelsOn, plainValuesOn, useNovice } from "@/stores/novice";

import { EditActions, SaveErrorBanner } from "./EditActions";
import { ErrorPanel } from "./ErrorPanel";
import { Banner, CommitModeSwitch, DismissButton, TxBanner, TxButtons } from "./TxControls";
import { tr, trx } from "@/i18n";

// The table's 说明 page (1.8.0): loaded the first time one is shown.
const TableNotesPanel = lazy(() => import("@/components/notes/TableNotesPanel"));

export function TableTabView({ tab }: { tab: TableTab }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const { loadPage, setSort, setFilter, refreshTable, setCommitMode, saveEdits, previewEdits, discardEdits, undoEdit, redoEdit } =
    useTabs.getState();
  const from = tab.page * tab.pageSize;
  const shown = tab.result?.rows.length ?? 0;
  const lastPage = tab.totalRows !== null ? Math.max(0, Math.ceil(tab.totalRows / tab.pageSize) - 1) : null;
  const prod = cfg?.environment === "prod";
  const dialect = cfg?.kind ?? "sqlite";
  const count = editCount(tab.edits);
  const busy = tab.loading || tab.saving || tab.txBusy;
  const canEdit = !!tab.meta && !tab.meta.readOnly && !!tab.meta.key;
  const open = txOpen(tab);
  // 新手界面 (1.15.0): simple mode opens tables read-only until 「编辑」 (this tab only). Unsaved
  // edits or an open transaction keep the tab editable whatever the mode: switching to simple
  // mode never hides 保存 / 放弃 / 撤销 or the transaction buttons (the tab is marked as being
  // edited, so 「完成编辑」 asks first as usual).
  const simpleMode = useNovice((s) => s.mode === "simple");
  const lockedByMode = useNovice((s) => s.mode === "simple" && !s.editing[tab.id]);
  const locked = lockedByMode && count === 0 && !open;
  useEffect(() => {
    if (lockedByMode && (count > 0 || open)) useNovice.getState().setEditing(tab.id, true);
  }, [lockedByMode, count, open, tab.id]);
  const editable = canEdit && !locked;
  const blocked = blockedWhy(tab, useConnections((s) => s.places[tab.connId]));

  const [chart, setChart] = useChartState(tab.id, "t", null);
  const chartOn = chart.show && !!tab.result && !tab.error;
  const toggleChart = useCallback(() => {
    if (!chart.show) markChartOpen();
    setChart({ ...chart, show: !chart.show });
  }, [chart, setChart]);
  useEffect(() => registerChartToggle(tab.id, toggleChart), [tab.id, toggleChart]);

  const [draft, setDraft] = useState(tab.filter);
  useEffect(() => setDraft(tab.filter), [tab.filter]);
  // The notes page stays mounted once shown, so switching back keeps an unsaved draft.
  const [notesMounted, setNotesMounted] = useState(!!tab.notesView);
  useEffect(() => {
    if (tab.notesView) setNotesMounted(true);
  }, [tab.notesView]);
  const brief = useNotes((s) => s.briefs[`${tab.connId}\u0000${tab.table.database}`]);
  useEffect(() => void useNotes.getState().brief(tab.connId, tab.table.database), [tab.connId, tab.table.database]);
  const noteLine = firstLines(brief?.table(tab.table.schema ?? null, tab.table.name)?.text, 2, 200);

  const cycleSort = (column: string) => {
    const s = tab.sort;
    const next =
      s?.column !== column ? { column, descending: false } : !s.descending ? { column, descending: true } : null;
    void setSort(tab.id, next);
  };

  return (
    <div className="flex h-full min-h-0 flex-col">
      <Toolbar
        prod={prod}
        className="px-2"
        end={
          editable && (
            <EditActions
              busy={busy}
              saving={tab.saving}
              count={count}
              canUndo={tab.undo.length > 0}
              canRedo={tab.redo.length > 0}
              manual={tab.commitMode === "manual"}
              onUndo={() => undoEdit(tab.id)}
              onRedo={() => redoEdit(tab.id)}
              onPreview={() => void previewEdits(tab.id)}
              onDiscard={() => discardEdits(tab.id)}
              onSave={() => void saveEdits(tab.id)}
              keepSave={simpleMode}
              blocked={blocked}
            />
          )
        }
      >
        <span className="flex max-w-[40%] shrink-0 items-center gap-1.5 pl-1">
          <Table2 className="size-3.5 shrink-0 text-muted-foreground" />
          <span
            className="min-w-0 truncate text-[13px] font-medium"
            title={[[tab.table.database, tab.table.schema, tab.table.name].filter(Boolean).join("."), noteLine].filter(Boolean).join("\n")}
            data-tb-keep=""
          >
            {tab.table.schema ? `${tab.table.schema}.` : ""}
            {tab.table.name}
          </span>
          {tab.meta?.readOnly && (
            <span
              className="flex shrink-0 items-center gap-0.5 rounded bg-muted px-1.5 py-px text-[10.5px] text-muted-foreground"
              title={tab.meta.readOnly.message}
            >
              <Lock className="size-2.5" />
              {tr("tabs.readOnlyTitle")}</span>
          )}
        </span>
        <Button
          variant="ghost"
          size="icon-sm"
          title={tr("tabs.refresh", { refresh: SHORTCUT_LABELS.refresh })}
          onClick={() => void refreshTable(tab.id)}
          disabled={busy}
        >
          {tab.loading ? <Loader2 className="animate-spin" /> : <RefreshCw />}
        </Button>
        <Button
          variant="ghost"
          size="icon-sm"
          title={tr("tabs.export", { export: SHORTCUT_LABELS.export, filterNote: tab.filter || tab.sort ? tr("tabs.exportOnlyFilteredSortedRows") : "" })}
          onClick={() =>
            useTransfers.getState().openExport({
              kind: "table",
              connId: tab.connId,
              table: tab.table,
              filter: tab.filter,
              sort: tab.sort,
            })
          }
        >
          <Download />
        </Button>
        {!tab.meta?.readOnly && !locked && (
          <Button
            variant="ghost"
            size="icon-sm"
            title={tr("tabs.importDataImport", { import_data: SHORTCUT_LABELS.import_data })}
            blocked={blocked}
            disabled={tab.saving}
            onClick={() =>
              useTransfers.getState().openImport({
                connId: tab.connId,
                database: tab.table.database,
                schema: tab.table.schema ?? null,
                table: tab.table.name,
                from: tab.from,
              })
            }
          >
            <Upload />
          </Button>
        )}
        {editable && (
          <TbGroup>
            <div className="mx-0.5 h-4 w-px bg-border" />
            <CommitModeSwitch
              table
              mode={tab.commitMode}
              disabled={busy}
              onChange={(m) => void setCommitMode(tab.id, m)}
            />
            <TxButtons tab={tab} busy={busy} keep={simpleMode} />
          </TbGroup>
        )}

        <div className="ml-auto flex shrink-0 items-center gap-1">
          <Button
            variant={tab.notesView ? "secondary" : "ghost"}
            size="sm"
            title={tab.notesView ? tr("tabs.backData") : tr("tabs.tableNotesColumnMeaningsValue")}
            onClick={() => useTabs.getState().setTableNotesView(tab.id, !tab.notesView)}
          >
            <NotebookText />
            <TbText keep={simpleMode}>{tr("sidebar.notes")}</TbText>
          </Button>
          {!tab.notesView && <ChartToggle show={chart.show} onChange={(show) => setChart({ ...chart, show })} />}
          {!tab.notesView && (dialect === "postgres" || dialect === "mysql" || dialect === "sqlite") && <DisplayToggles tab={tab} />}
          {prod && <ProdBadge className="mr-1" />}
          {canEdit && !tab.notesView && <EditToggle tab={tab} locked={locked} busy={busy} blocked={blocked} />}
          {editable && (
            <Button
              variant="ghost"
              size="sm"
              blocked={blocked}
              disabled={busy}
              onClick={() => tabActions(tab.id)?.table?.command("add_row")}
              title={tr("tabs.addRow", { add_row: SHORTCUT_LABELS.add_row })}
            >
              <Plus />
              <TbText keep={simpleMode}>{tr("palette.addRow")}</TbText>
            </Button>
          )}
        </div>
      </Toolbar>

      {notesMounted && (
        <Suspense fallback={null}>
          <TableNotesPanel
            className={tab.notesView ? undefined : "hidden"}
            connId={tab.connId}
            database={tab.table.database}
            schema={tab.table.schema ?? null}
            name={tab.table.name}
            kind="table"
            columns={tab.meta?.columns.map((c) => ({ name: c.name, type: c.typeName }))}
          />
        </Suspense>
      )}
      <div className={cn("flex h-8 shrink-0 items-center gap-2 border-b border-border px-2 text-xs", tab.notesView && "hidden")}>
        <form
          className="flex min-w-0 flex-1 items-center gap-1.5"
          onSubmit={(e) => {
            e.preventDefault();
            void setFilter(tab.id, draft);
          }}
        >
          <Filter className={cn("size-3.5 shrink-0", tab.filter ? "text-primary" : "text-muted-foreground")} />
          <span className="shrink-0 font-mono text-[11px] text-muted-foreground">WHERE</span>
          <input
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape" && draft !== tab.filter) {
                e.preventDefault();
                e.stopPropagation();
                setDraft(tab.filter);
              }
            }}
            spellCheck={false}
            autoComplete="off"
            disabled={tab.saving}
            placeholder={tr("tabs.filterEGStatusPaid")}
            className="h-6 min-w-0 flex-1 rounded-md border border-transparent bg-transparent px-1.5 font-mono text-[12px] outline-none placeholder:font-sans placeholder:text-faint-foreground hover:border-border focus:border-primary disabled:opacity-50"
          />
          {draft !== tab.filter && <span className="shrink-0 text-faint-foreground">{tr("tabs.returnApply")}</span>}
          {tab.filter && (
            <button
              type="button"
              title={tr("tabs.clearFilter")}
              disabled={tab.saving}
              onClick={() => void setFilter(tab.id, "")}
              className="flex size-5 shrink-0 items-center justify-center rounded text-muted-foreground hover:bg-hover hover:text-foreground disabled:pointer-events-none disabled:opacity-50"
            >
              <X className="size-3" />
            </button>
          )}
        </form>
        <div className="flex shrink-0 items-center gap-1 text-muted-foreground">
          <span className="mr-1 tabular-nums">
            {shown > 0 ? `${formatCount(from + 1)}–${formatCount(from + shown)}` : "0"}
            {tab.totalRows !== null && ` / ${formatCount(tab.totalRows)}`}
          </span>
          <Button
            variant="ghost"
            size="icon-sm"
            title={tr("tabs.previousPageChangesKept")}
            disabled={tab.page === 0 || busy}
            onClick={() => void loadPage(tab.id, { page: tab.page - 1 })}
          >
            <ChevronLeft />
          </Button>
          <span className="min-w-14 text-center tabular-nums">
            {tr("tabs.page", { page: tab.page + 1, lastPage: lastPage !== null && ` / ${lastPage + 1}` })}</span>
          <Button
            variant="ghost"
            size="icon-sm"
            title={tr("tabs.nextPageChangesKept")}
            disabled={!tab.result?.hasMore || busy}
            onClick={() => void loadPage(tab.id, { page: tab.page + 1 })}
          >
            <ChevronRight />
          </Button>
          <select
            value={tab.pageSize}
            onChange={(e) => void loadPage(tab.id, { pageSize: Number(e.target.value) })}
            className="ml-1 h-6 rounded-md border border-border bg-transparent px-1.5 text-xs text-foreground"
            title={tr("tabs.rowsPerPage")}
            disabled={busy}
          >
            {PAGE_SIZES.map((n) => (
              <option key={n} value={n}>
                {tr("tabs.rowsPage", { n })}</option>
            ))}
          </select>
        </div>
      </div>

      <div className={tab.notesView ? "hidden" : "contents"}>
      <ReadOnlyBanner tab={tab} />
      <TxBanner tab={tab} busy={busy} />
      <SaveErrorBanner
        err={tab.saveError}
        onLocate={tab.saveError?.ref ? () => tabActions(tab.id)?.table?.locate(tab.saveError!.ref!) : undefined}
        onDismiss={() => useTabs.getState().dismissSaveError(tab.id)}
      />
      {open && tab.tx?.status === "active" && tab.commitMode === "manual" && !tab.saveError && (
        <Banner tone="warning" icon={<GitCommitHorizontal />}>
          <span>
            <b className="font-semibold">{tr("layout.transaction")}</b>{trx("tabs.savedChanges", { txCommit: <span className="opacity-70">{SHORTCUT_LABELS.tx_commit}</span>, txRollback: <span className="opacity-70">{SHORTCUT_LABELS.tx_rollback}</span> })}</span>
        </Banner>
      )}

      <div className="relative min-h-0 flex-1">
        {tab.error ? (
          <ErrorPanel error={tab.error} />
        ) : tab.result ? (
          tab.result.columns.length > 0 ? (
            chartOn ? (
              <LazyChart
                result={tab.result}
                state={chart}
                onChange={setChart}
                exportName={`${tab.table.name}-chart`}
                partial={
                  tab.result.hasMore || tab.page > 0
                    ? {
                        text: tr("tabs.onlyRowsPageCharted", { shown: formatCount(shown), rowsTotal: tab.totalRows !== null ? tr("tabs.rowsTotal", { totalRows: formatCount(tab.totalRows) }) : "" }),
                        onLoadAll: () => chartAllRows(tab, dialect, chart),
                        loadAllLabel: tr("tabs.chartAllRowsQuery"),
                        loadAllTitle: tr("tabs.openNewQueryTabReads"),
                      }
                    : null
                }
              />
            ) : (
              <TableGrid tab={tab} dialect={dialect} rowOffset={from} onSort={tab.saving ? undefined : cycleSort} locked={locked && canEdit} />
            )
          ) : (
            <div className="flex h-full items-center justify-center text-xs text-muted-foreground">{tr("tabs.noColumns")}</div>
          )
        ) : (
          <div className="flex h-full items-center justify-center text-xs text-muted-foreground">
            <Loader2 className="mr-1.5 size-3.5 animate-spin" /> {tr("sidebar.loading")}</div>
        )}
      </div>
      </div>
    </div>
  );
}

/**
 * A table page's chart over every row: a query tab with the same filter and sort, already in
 * chart view with the same settings, that loads all rows (全部加载) once the first are in.
 */
function chartAllRows(tab: TableTab, kind: DbKind, chart: ChartState) {
  const q = (s: string) => quoteIdent(s, kind === "mysql" ? "mysql" : "ansi");
  let sql = selectStarSql(kind, tab.table).replace(/\s+LIMIT 100;$/, "");
  if (tab.filter.trim()) sql += ` WHERE ${tab.filter.trim()}`;
  if (tab.sort) sql += ` ORDER BY ${q(tab.sort.column)}${tab.sort.descending ? " DESC" : ""}`;
  sql += ";";
  const tabs = useTabs.getState();
  const id = tabs.newQuery({ connId: tab.connId, database: tab.table.database, from: tab.from });
  if (!id) return;
  setTabChart(id, "r0", { show: true, spec: chart.spec, for: normStatement(sql) });
  tabs.patchTab(id, { autoLoadAll: true });
  insertIntoTab(id, sql, { run: true });
}

/** Views and tables without a usable key: why, and what would make it editable. */
function ReadOnlyBanner({ tab }: { tab: TableTab }) {
  const [hidden, setHidden] = useState(false);
  const ro = tab.meta?.readOnly;
  if (tab.metaError && !hidden) {
    return (
      <Banner tone="warning" icon={<AlertTriangle />}>
        <span className="min-w-0">
          {trx("tabs.couldntReadTableStructureView", { message: <span className="text-muted-foreground">{tab.metaError.message}</span> })}
        </span>
        <DismissButton onClick={() => setHidden(true)} />
      </Banner>
    );
  }
  if (!ro || hidden) return null;
  return (
    <Banner tone="info" icon={ro.code === "no_key" ? <Lock /> : <Eye />}>
      <span className="min-w-0 py-0.5 leading-relaxed">
        <b className="font-semibold">{tr("tabs.readOnlyTitle")}</b>{tr("tabs.colonMessage", { message: ro.message })}
        {ro.hint && (
          <>
            <br />
            <span className="text-muted-foreground">{hintText(ro.hint)}</span>
          </>
        )}
      </span>
      <DismissButton onClick={() => setHidden(true)} />
    </Banner>
  );
}

/** The hint with its SQL set in monospace. */
function hintText(hint: string) {
  // A trailing full stop (Chinese or English) stays outside the code.
  const m = /^(.*?)((?:ALTER|CREATE)\s.+?)([\u3002.]?)$/s.exec(hint);
  if (!m) return hint;
  return (
    <>
      {m[1]}
      <code className="selectable rounded bg-background/70 px-1 py-px font-mono text-[11.5px] text-foreground">{m[2]}</code>
      {m[3]}
    </>
  );
}

/** 新手界面 (1.15.0): 「编辑」 / 「完成编辑」 in simple mode. Editing is the full interface's own
 *  (the same save path, previews, backups and production confirmations). Finishing with unsaved
 *  changes or an open transaction asks first, like closing the tab. */
function EditToggle({ tab, locked, busy, blocked }: { tab: TableTab; locked: boolean; busy: boolean; blocked: string | null }) {
  const simple = useNovice((s) => s.mode === "simple");
  if (!simple) return null;
  if (locked) {
    return (
      <Button variant="secondary" size="sm" data-testid="table-edit" blocked={blocked} title={tr("novice.editHint")} onClick={() => useNovice.getState().setEditing(tab.id, true)}>
        <Pencil />
        <TbText keep>{tr("novice.edit")}</TbText>
      </Button>
    );
  }
  const finish = async () => {
    const tabs = useTabs.getState();
    const action = tr("novice.finishingEdit");
    if (!(await tabs.resolveUnsaved((t) => t.id === tab.id, action))) return;
    if (!(await tabs.resolveOpenTx((t) => t.id === tab.id, action))) return;
    useNovice.getState().setEditing(tab.id, false);
  };
  return (
    <Button variant="secondary" size="sm" data-testid="table-done" disabled={busy} onClick={() => void finish()}>
      <Check />
      <TbText keep>{tr("novice.doneEditing")}</TbText>
    </Button>
  );
}

/** 新手界面 (1.15.0): related names and values in plain words, each on or off per connection
 *  (remembered in novice.json). Default: on in simple mode (names off on production), off in
 *  full mode. */
function DisplayToggles({ tab }: { tab: TableTab }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const fkOn = useNovice((s) => fkLabelsOn(s, cfg));
  const plain = useNovice((s) => plainValuesOn(s, cfg));
  const prod = cfg?.environment === "prod";
  return (
    <>
      <Button
        variant={fkOn ? "secondary" : "ghost"}
        size="icon-sm"
        data-testid="toggle-fk-labels"
        aria-pressed={fkOn}
        title={`${tr("novice.fkLabelsToggle")}\n${tr("novice.fkLabelsToggleHint")}${prod ? `\n${tr("novice.fkLabelsProdHint")}` : ""}`}
        onClick={() => cfg && void useNovice.getState().setFkLabels(cfg.id, !fkOn).catch(saveFailed)}
      >
        <Link2 />
      </Button>
      <Button
        variant={plain ? "secondary" : "ghost"}
        size="icon-sm"
        data-testid="toggle-plain-values"
        aria-pressed={plain}
        title={`${tr("novice.plainValuesToggle")}\n${tr("novice.plainValuesToggleHint")}`}
        onClick={() => cfg && void useNovice.getState().setPlainValues(cfg.id, !plain).catch(saveFailed)}
      >
        <Binary />
      </Button>
    </>
  );
}
