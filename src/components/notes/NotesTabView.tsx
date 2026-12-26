// 库的说明 (1.8.0): one database's notes at a glance — how much is described, the tables
// (click one to edit its notes), proposals from AI agents waiting for the owner, the glossary
// and example queries; collecting facts for every table (progress, cancel), Markdown export /
// import with per-item conflicts, and PostgreSQL / MySQL comments both ways. Loaded the first
// time the tab opens (⌥⌘I, ⌘K, 工具 › 库的说明).
import { useLocalDraft } from "@/lib/localDrafts";
import { listen } from "@tauri-apps/api/event";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  AlertTriangle,
  BookOpen,
  Bot,
  Check,
  Download,
  FileDown,
  FileUp,
  Inbox,
  Loader2,
  NotebookText,
  Pencil,
  Plus,
  RefreshCw,
  Search,
  Trash2,
  Upload,
  X,
} from "lucide-react";
import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";

import { DbIcon } from "@/components/connection/DbIcon";
import { Button } from "@/components/ui/button";
import { confirmAction, confirmWithOption } from "@/components/ui/confirm";
import { useHoldAfterRun } from "@/hooks/useClickHold";
import { registerTabActions } from "@/lib/commands";
import {
  agoText,
  type Conflict,
  coverage,
  type Example,
  type FactsEvent,
  type Fields,
  lineDiff,
  type MdImportPreview,
  notesApi,
  type Only,
  type Overview,
  type OverviewTable,
  percent,
  proposalDiff,
  type ProposalView,
  tableKey,
  type TargetKind,
  type Term,
  type ValueNote,
} from "@/lib/notes";
import type { DbError } from "@/lib/types";
import { cn, formatCount } from "@/lib/utils";
import { saveDialog } from "@/lib/saveDialog";
import { schemasKey, tablesKey, useConnections } from "@/stores/connections";
import { useNotes } from "@/stores/notes";
import { type NotesTab, useTabs } from "@/stores/tabs";
import { locale, tr } from "@/i18n";

const TableNotesPanel = lazy(() => import("./TableNotesPanel"));

type Section = "overview" | "proposals" | "glossary" | "examples";

/** Rows shown before asking for a filter (a database can have thousands of tables). */
const LIST_LIMIT = 400;

interface Row extends OverviewTable {
  known: boolean;
}

export default function NotesTabView({ tab, active }: { tab: NotesTab; active: boolean }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const kind = cfg?.kind;
  const version = useNotes((s) => s.version);
  const patchTab = useTabs((s) => s.patchTab);
  const [data, setData] = useState<Overview | null>(null);
  const [error, setError] = useState<DbError | null>(null);
  const [section, setSection] = useState<Section>(tab.focus === "proposals" ? "proposals" : tab.focus === "glossary" ? "glossary" : "overview");
  const [picked, setPicked] = useState<{ schema: string | null; name: string; kind: TargetKind } | null>(tab.focusTable ?? null);
  const [filter, setFilter] = useState("");
  const [job, setJob] = useState<{ id: string; done: number; total: number; current: string } | null>(null);
  const lastProgress = useRef(0);
  const [notice, setNotice] = useState<{ text: string; tone?: "error" } | null>(null);
  const [mdImport, setMdImport] = useState<MdImportPreview | null>(null);
  // 从注释导入 is greyed while it reads the comments (on a server far away, a double-click used to
  // run it twice), and the second click of a double-click is held a moment after: it would fill
  // nothing and say so over what the first one filled.
  const [importing, setImporting] = useState(false);
  const importHold = useHoldAfterRun(importing);

  useEffect(() => {
    if (tab.focus === "proposals" || tab.focus === "glossary") setSection(tab.focus);
    else if (tab.focus === "overview") setSection("overview");
    if (tab.focusTable) {
      setSection("overview");
      setPicked(tab.focusTable);
    }
  }, [tab.focusNonce]); // eslint-disable-line react-hooks/exhaustive-deps

  const load = useCallback(async () => {
    try {
      const o = await notesApi.overview(tab.connId, tab.database);
      setData(o);
      setError(null);
    } catch (e) {
      setError(e as DbError);
    }
  }, [tab.connId, tab.database]);

  useEffect(() => {
    if (active) void load();
  }, [active, load, version]);

  useEffect(
    () =>
      registerTabActions(tab.id, {
        refresh: () => void load(),
      }),
    [tab.id, load],
  );

  // The database's tables (to count what has no notes yet): the sidebar's lists and the
  // completion cache, loaded once.
  const tablesState = useConnections((s) => s.tables);
  const completion = useConnections((s) => s.completion[schemasKey(tab.connId, tab.database)]);
  const connected = useConnections((s) => s.status[tab.connId]?.state === "connected");
  useEffect(() => {
    if (!(kind === "postgres" || kind === "mysql" || kind === "sqlite") || completion) return;
    const c = useConnections.getState();
    if (connected) void c.loadCompletion(tab.connId, tab.database).catch(() => {});
    else if ((c.status[tab.connId]?.state ?? "idle") === "idle") {
      // Not connected yet: connect quietly when no password has to be asked (notes work
      // without the database; only the totals need it).
      const cfg = c.getConfig(tab.connId);
      if (cfg && (cfg.kind === "sqlite" || cfg.savePassword)) void c.connect(tab.connId).catch(() => {});
    }
  }, [kind, connected, tab.connId, tab.database, completion]);

  const rows: Row[] = useMemo(() => {
    const out = new Map<string, Row>();
    const key = (schema: string | null | undefined, name: string) => `${schema ?? ""}\u0000${name}`;
    for (const t of data?.tables ?? []) out.set(key(t.schema, t.name), { ...t, known: false });
    const targetKind: TargetKind = kind === "mongodb" ? "collection" : kind === "redis" ? "keyPattern" : "table";
    const add = (schema: string | null, name: string, columns: number) => {
      const k = key(schema, name);
      const r = out.get(k);
      if (r) {
        r.known = true;
        if (!r.columns) r.columns = columns;
      } else out.set(k, { schema, name, kind: targetKind, hasText: false, notedColumns: 0, columns, enumHints: 0, known: true });
    };
    if (completion) for (const t of completion) add(t.schema ?? null, t.name, t.columns.length);
    else {
      const sep = tablesKey("", "", "")[0];
      for (const [k, list] of Object.entries(tablesState)) {
        const [id, db, schema] = k.split(sep);
        if (id !== tab.connId || db !== tab.database) continue;
        for (const t of list) add(schema || null, t.name, 0);
      }
    }
    return [...out.values()].sort((a, b) => (a.schema ?? "").localeCompare(b.schema ?? "") || a.name.localeCompare(b.name));
  }, [data, completion, tablesState, kind, tab.connId, tab.database]);

  const cov = useMemo(() => coverage(rows), [rows]);
  const shown = useMemo(() => {
    const q = filter.trim().toLowerCase();
    const list = q ? rows.filter((r) => r.name.toLowerCase().includes(q) || (r.text ?? "").toLowerCase().includes(q) || (r.schema ?? "").toLowerCase().includes(q)) : rows;
    return { list: list.slice(0, LIST_LIMIT), more: Math.max(0, list.length - LIST_LIMIT) };
  }, [rows, filter]);

  // ---- Facts for the whole database -------------------------------------------------------
  useEffect(() => {
    if (!job) return;
    const un = listen<FactsEvent>("notes-facts", (e) => {
      const p = e.payload;
      if (p.job !== job.id) return;
      if (p.finished) {
        setJob(null);
        patchTab(tab.id, { busy: false, status: null });
        setNotice(
          p.error
            ? { text: p.error.message, tone: "error" }
            : { text: p.cancelled ? tr("notes.canceledCollectedTables", { tables: p.tables ?? 0 }) : tr("notes.collectionDoneTablesCollectionsKey", { tables: formatCount(p.tables ?? 0) }) },
        );
        void load();
      } else {
        // One event per table: on thousands of fast tables, re-rendering for each one starves the
        // webview, so show at most ~8 updates a second.
        const now = performance.now();
        if (now - lastProgress.current < 120 && p.done < p.total) return;
        lastProgress.current = now;
        setJob({ id: job.id, done: p.done, total: p.total, current: p.current });
        patchTab(tab.id, { busy: true, status: { text: tr("notes.collectingFacts", { done: p.done, total: p.total, current: p.current }) } });
      }
    });
    return () => void un.then((f) => f());
  }, [job?.id]); // eslint-disable-line react-hooks/exhaustive-deps

  const collectAll = async () => {
    setNotice(null);
    try {
      const prod = cfg?.environment === "prod";
      const plan = await notesApi.factsPlan(tab.connId, tab.database, null);
      const ok = await confirmAction({
        title: tr("notes.collectFacts", { database: tab.database }),
        tone: prod ? "prod" : "default",
        message: tr("notes.samplesTablesCollectionsReadOnly", { productionNote: prod ? tr("notes.productionConnection") : "", tables: formatCount(plan.tables), sensitiveNote: plan.skippedSensitive ? tr("notes.sensitiveColumnsRecordOnlyType", { skippedSensitive: plan.skippedSensitive }) : "", statementsCount: plan.statements.length, checkedNote: prod ? tr("notes.theyreCheckedAgainstWhatSee") : "" }),
        items: plan.statements.map((text) => ({ text, notes: [] })),
        foldItemsAfter: 30,
        confirmLabel: tr("notes.startCollecting"),
      });
      if (!ok) return;
      const id = await notesApi.factsStart(tab.connId, tab.database, null, prod, plan.token);
      setJob({ id, done: 0, total: plan.tables, current: "" });
      patchTab(tab.id, { busy: true, status: { text: tr("notes.collectFactsMenu") } });
    } catch (e) {
      setNotice({ text: (e as DbError).message, tone: "error" });
    }
  };

  // ---- Markdown ----------------------------------------------------------------------------
  const exportMd = async () => {
    setNotice(null);
    try {
      const name = await notesApi.mdFileName(tab.database);
      const choice = await confirmWithOption({
        title: tr("notes.exportNotesMarkdown"),
        message: tr("notes.exportedFileGoodProjectsGit"),
        checkbox: {
          label: tr("notes.includeValueMeaningsSensitiveColumns"),
          warning: tr("notes.theseDescribeValuesSensitiveColumns"),
        },
        confirmLabel: tr("notes.chooseLocation"),
      });
      if (!choice.ok) return;
      const path = await saveDialog({ title: tr("notes.exportNotesMarkdown"), defaultPath: name, filters: [{ name: "Markdown", extensions: ["md"] }] });
      if (!path) return;
      const r = await notesApi.exportMd(tab.connId, tab.database, path, choice.checked);
      setNotice({
        text: tr("notes.exportedItems", { items: r.items, path, sensitiveNote: r.sensitiveLeftOut ? tr("notes.valueMeaningsSensitiveColumnsWerent", { sensitiveLeftOut: r.sensitiveLeftOut }) : "" }),
      });
    } catch (e) {
      setNotice({ text: (e as DbError).message, tone: "error" });
    }
  };

  const importMd = async () => {
    setNotice(null);
    try {
      const path = await openDialog({ title: tr("notes.importNotesMarkdown"), multiple: false, directory: false, filters: [{ name: "Markdown", extensions: ["md"] }] });
      if (typeof path !== "string") return;
      const p = await notesApi.importMdPreview(tab.connId, tab.database, path);
      if (!p.conflicts.length && !p.added) {
        setNotice({ text: tr("notes.itemsFileSameNowNothing", { same: p.same }) });
        return;
      }
      setMdImport(p);
    } catch (e) {
      setNotice({ text: (e as DbError).message, tone: "error" });
    }
  };

  // ---- Comments ----------------------------------------------------------------------------
  const sqlComments = kind === "postgres" || kind === "mysql";

  const importComments = async () => {
    setNotice(null);
    setImporting(true);
    try {
      const n = await notesApi.importComments(tab.connId, tab.database);
      setNotice({ text: n ? tr("notes.filledEmptyNotesDatabaseComments", { n }) : tr("notes.nothingFillEveryPlaceComment") });
    } catch (e) {
      setNotice({ text: (e as DbError).message, tone: "error" });
    } finally {
      setImporting(false);
    }
  };

  /** `only` + `allowRebuild`: writing again the tables MySQL would only change by rebuilding them. */
  const writeBack = async (only: Only = null, allowRebuild = false) => {
    setNotice(null);
    try {
      const p = await notesApi.commentsPlan(tab.connId, tab.database, only, allowRebuild);
      const count = p.tables.reduce((n, t) => n + t.statements.length, 0);
      if (!count) {
        await notesApi.commentsCancel(p.token).catch(() => {});
        setNotice({ text: tr("notes.databaseCommentsAlreadyMatchNotes", { warnings: p.warnings.length ? tr("notes.warningsInParens", { warnings: p.warnings.join(tr("common.semiSep")) }) : "" }) });
        return;
      }
      const rebuild = p.tables.filter((t) => t.mayRebuild).map((t) => tableKey(t.schema, t.table));
      const ok = await confirmAction({
        title: tr("notes.writeNotesBackDatabaseComments"),
        tone: p.production ? "prod" : rebuild.length ? "danger" : "default",
        message: [
          tr("notes.changesCommentsTablesStatementsState", { tablesCount: p.tables.length, count, mysqlNote: kind === "mysql" ? tr("notes.mySQLColumnDefinitionsComeSHOW") : "" }),
          ...(rebuild.length ? [tr("notes.noteCantUseALGORITHMINSTANT", { rebuild: rebuild.join(tr("common.listSep")) })] : []),
          ...(p.sensitiveWithoutValues.length
            ? [tr("notes.sensitiveColumnsOnlyMeaningUnit", { sensitiveWithoutValues: p.sensitiveWithoutValues.join(tr("common.listSep")) })]
            : []),
          ...p.warnings.map((w) => tr("notes.note", { w })),
        ].join("\n"),
        items: p.tables.flatMap((t) => t.statements.map((text) => ({ text, notes: t.mayRebuild ? [tr("notes.mayRebuildWholeTables")] : [] }))),
        foldItemsAfter: 30,
        typeToConfirm: p.production ? p.confirmName : undefined,
        typeLabel: tr("users.typeDatabaseName"),
        confirmLabel: rebuild.length ? tr("notes.runMayRebuildTables") : tr("common.run"),
      });
      if (!ok) {
        await notesApi.commentsCancel(p.token).catch(() => {});
        return;
      }
      const r = await notesApi.commentsApply(p.token, p.production ? p.confirmName : null);
      const lines: string[] = [];
      if (r.done.length) lines.push(tr("notes.wroteCommentsBackTables", { doneCount: r.done.length }));
      if (r.failed) {
        lines.push(
          r.partial.length
            ? tr("notes.wasOnlyPartlyChangedStatements", { failed: r.failed, partialCount: r.partial.length, message: r.error?.message ?? "" })
            : tr("notes.failedNothingChanged", { failed: r.failed, message: r.error?.message ?? "" }),
        );
      }
      if (r.notRun.length) lines.push(tr("notes.notRun", { notRun: r.notRun.join(tr("common.listSep")) }));
      if (r.definitionChanged.length) lines.push(tr("notes.theseColumnsDefinitionsDifferAfter", { definitionChanged: r.definitionChanged.join(tr("common.listSep")) }));
      if (r.needsRebuild.length) lines.push(tr("notes.notWrittenMySQLNeedsRebuild", { needsRebuild: r.needsRebuild.map(([s, t]) => tableKey(s, t)).join(tr("common.listSep")) }));
      setNotice({ text: lines.join(tr("common.semiSep")) || tr("tabs.noChanges"), tone: r.failed || r.definitionChanged.length || r.needsRebuild.length ? "error" : undefined });
      if (r.needsRebuild.length) {
        const again = await confirmAction({
          title: tr("notes.writingBackNeedsTableRebuild"),
          tone: "danger",
          message: tr("notes.mySQLCantChangeCommentsOnline", { needsRebuild: r.needsRebuild.map(([s, t]) => tableKey(s, t)).join(tr("common.listSep")) }),
          confirmLabel: tr("notes.seeStatements"),
        });
        if (again) await writeBack(r.needsRebuild, true);
      }
    } catch (e) {
      setNotice({ text: (e as DbError).message, tone: "error" });
    }
  };

  const proposals = data?.proposals ?? [];

  return (
    <div className="relative flex h-full min-h-0 flex-col">
      <div className="flex h-10 shrink-0 items-center gap-2 border-b border-border px-3">
        <NotebookText className="size-4 text-muted-foreground" />
        <span className="text-[13px] font-medium">{tr("sidebar.databaseNotes")}</span>
        <span className="flex min-w-0 items-center gap-1 truncate text-xs text-muted-foreground">
          {kind && <DbIcon kind={kind} className="size-3" muted />}
          {cfg?.name} · {tab.database}
        </span>
        <div className="ml-auto flex items-center gap-1">
          {job ? (
            <>
              <span className="flex items-center gap-1 text-xs text-muted-foreground">
                <Loader2 className="size-3 animate-spin" />
                {tr("notes.collectingFactsDone", { done: job.done, total: job.total })}
                {job.current && <span className="max-w-40 truncate font-mono">{job.current}</span>}
              </span>
              <Button variant="ghost" size="sm" onClick={() => void notesApi.factsCancel(job.id)}>
                <X />
                {tr("tabs.cancel")}</Button>
            </>
          ) : (
            <Button variant="ghost" size="sm" onClick={() => void collectAll()} title={tr("notes.samplesEachTableNullRatio")}>
              <RefreshCw />
              {tr("notes.collectFactsTitle")}</Button>
          )}
          <Button variant="ghost" size="sm" onClick={() => void exportMd()} title={tr("notes.exportMarkdownFixedOrderGood")}>
            <FileDown />
            {tr("transfer.exportVerb")}</Button>
          <Button variant="ghost" size="sm" onClick={() => void importMd()} title={tr("notes.importMarkdownChoosingConflictsOne")}>
            <FileUp />
            {tr("transfer.import")}</Button>
          {sqlComments && (
            <>
              <div className="mx-0.5 h-4 w-px bg-border" />
              <Button variant="ghost" size="sm" disabled={importing} hold={importHold} onClick={() => void importComments()} title={tr("notes.fillEmptyNotesDatabasesTable")}>
                {importing ? <Loader2 className="animate-spin" /> : <Download />}
                {tr("notes.importComments")}</Button>
              <Button variant="ghost" size="sm" onClick={() => void writeBack()} title={tr("notes.writeNotesTableColumnComments")}>
                <Upload />
                {tr("notes.writeBackComments")}</Button>
            </>
          )}
        </div>
      </div>
      {notice && (
        <div
          role="status"
          className={cn(
            "flex shrink-0 items-center gap-1.5 border-b border-border px-3 py-1.5 text-xs",
            notice.tone === "error" ? "bg-destructive/10 text-destructive" : "bg-success/10 text-success",
          )}
        >
          {notice.tone === "error" ? <AlertTriangle className="size-3.5" /> : <Check className="size-3.5" />}
          <span className="min-w-0 flex-1 truncate" title={notice.text}>
            {notice.text}
          </span>
          <button type="button" onClick={() => setNotice(null)} className="text-muted-foreground hover:text-foreground">
            <X className="size-3" />
          </button>
        </div>
      )}

      <div className="flex min-h-0 flex-1">
        <nav className="flex w-44 shrink-0 flex-col gap-0.5 border-r border-border p-2 text-[13px]">
          <NavItem active={section === "overview"} onClick={() => setSection("overview")} icon={<BookOpen />} label={tr("notes.overview")} />
          <NavItem
            active={section === "proposals"}
            onClick={() => setSection("proposals")}
            icon={<Inbox />}
            label={tr("notes.pendingSuggestions")}
            count={proposals.length}
            highlight
          />
          <NavItem active={section === "glossary"} onClick={() => setSection("glossary")} icon={<NotebookText />} label={tr("notes.glossary")} count={data?.terms.length} />
          <NavItem active={section === "examples"} onClick={() => setSection("examples")} icon={<Pencil />} label={tr("notes.exampleQueries")} count={data?.examples.length} />
          {data && (
            <div className="mt-auto px-1.5 pt-2 text-[11px] text-faint-foreground" title={tr("notes.timeTakenReadOrganizeNotes")}>
              {tr("notes.itemsMs", { rowsCount: formatCount(rows.length), elapsedMs: data.elapsedMs.toFixed(0) })}</div>
          )}
        </nav>

        <div className="min-h-0 min-w-0 flex-1">
          {error ? (
            <div className="flex h-full items-center justify-center text-xs text-destructive">
              <AlertTriangle className="mr-1.5 size-3.5" />
              {error.message}
            </div>
          ) : !data ? (
            <div className="flex h-full items-center justify-center text-xs text-muted-foreground">
              <Loader2 className="mr-1.5 size-3.5 animate-spin" /> {tr("sidebar.loading")}</div>
          ) : section === "overview" ? (
            <div className="flex h-full min-h-0">
              <div className={cn("flex min-h-0 flex-col border-r border-border", picked ? "w-[42%] min-w-80" : "flex-1")}>
                <div className="grid shrink-0 grid-cols-4 gap-2 border-b border-border p-3">
                  <Stat label={kind === "redis" ? tr("notes.keyPatternsNotes") : kind === "mongodb" ? tr("notes.collectionsNotes") : tr("notes.tablesNotes")} value={`${cov.described}/${cov.tables}`} sub={percent(cov.described, cov.tables)} />
                  <Stat label={kind === "mongodb" ? tr("notes.fieldsNotes") : tr("notes.columnsNotes")} value={cov.columns ? `${formatCount(cov.noted)}/${formatCount(cov.columns)}` : formatCount(cov.noted)}
                    sub={cov.columns ? percent(cov.noted, cov.columns) : tr("notes.totalNumberColumnsKnownAfter")}
                  />
                  <Stat label={tr("notes.valueMeaningsFill")} value={String(cov.hints)} sub={tr("notes.columnsLookLikeStatusCodes")} tone={cov.hints ? "warning" : undefined} />
                  <Stat label={tr("notes.facts")} value={data.factsAt ? agoText(data.factsAt) : tr("notes.notCollected")} sub={data.factsTables ? tr("notes.items", { factsTables: formatCount(data.factsTables) }) : tr("notes.clickCollectFacts")} />
                </div>
                <div className="flex h-9 shrink-0 items-center gap-1.5 border-b border-border px-3">
                  <Search className="size-3.5 text-muted-foreground" />
                  <input
                    value={filter}
                    onChange={(e) => setFilter(e.target.value)}
                    placeholder={tr("notes.filterTableNamesNotes")}
                    spellCheck={false}
                    className="h-7 min-w-0 flex-1 bg-transparent text-[12.5px] outline-none placeholder:text-faint-foreground"
                  />
                </div>
                <div className="min-h-0 flex-1 overflow-auto">
                  {shown.list.length === 0 && (
                    <div className="p-6 text-center text-xs text-muted-foreground">
                      {rows.length ? tr("notes.noMatchingTables") : tr("notes.noNotesYetOpenTables")}
                    </div>
                  )}
                  {shown.list.map((r) => {
                    const sel = picked && picked.name === r.name && (picked.schema ?? null) === (r.schema ?? null);
                    return (
                      <button
                        key={`${r.schema ?? ""}.${r.name}`}
                        type="button"
                        onClick={() => setPicked({ schema: r.schema ?? null, name: r.name, kind: r.kind })}
                        className={cn(
                          "flex w-full items-start gap-2 border-b border-border/60 px-3 py-1.5 text-left hover:bg-hover",
                          sel && "bg-selection hover:bg-selection",
                        )}
                      >
                        <span className={cn("mt-1.5 size-1.5 shrink-0 rounded-full", r.hasText ? "bg-success" : "bg-border")} />
                        <span className="min-w-0 flex-1">
                          <span className="flex items-center gap-2">
                            <span className="truncate font-mono text-[12.5px]">
                              {r.schema ? <span className="text-muted-foreground">{r.schema}.</span> : null}
                              {r.name}
                            </span>
                            {!!r.enumHints && (
                              <span className="shrink-0 rounded bg-warning/15 px-1 text-[10.5px] text-warning" title={tr("notes.columnsLook")}>
                                {tr("notes.fill", { enumHints: r.enumHints })}</span>
                            )}
                            <span className="ml-auto shrink-0 text-[11px] text-muted-foreground tabular-nums">
                              {r.columns ? `${Math.min(r.notedColumns, r.columns)}/${r.columns}` : r.notedColumns ? tr("notes.columns", { notedColumns: r.notedColumns }) : ""}
                            </span>
                          </span>
                          {r.text && <span className="block truncate text-[11.5px] text-muted-foreground">{r.text.split("\n")[0]}</span>}
                        </span>
                      </button>
                    );
                  })}
                  {shown.more > 0 && <div className="p-3 text-center text-xs text-muted-foreground">{tr("notes.moreTypeNameFilter", { more: formatCount(shown.more) })}</div>}
                </div>
              </div>
              {picked && (
                <div className="flex min-h-0 min-w-0 flex-1 flex-col">
                  <div className="flex h-9 shrink-0 items-center gap-2 border-b border-border px-3 text-[12.5px]">
                    <span className="truncate font-mono font-medium">
                      {picked.schema ? `${picked.schema}.` : ""}
                      {picked.name}
                    </span>
                    <button type="button" title={tr("common.close")} onClick={() => setPicked(null)} className="ml-auto text-muted-foreground hover:text-foreground">
                      <X className="size-3.5" />
                    </button>
                  </div>
                  <Suspense fallback={null}>
                    <TableNotesPanel
                      key={`${picked.schema ?? ""}.${picked.name}`}
                      className="min-h-0 flex-1"
                      connId={tab.connId}
                      database={tab.database}
                      schema={picked.schema}
                      name={picked.name}
                      kind={picked.kind}
                      columns={completion
                        ?.find((t) => t.name === picked.name && (t.schema ?? null) === picked.schema)
                        ?.columns.map((c) => ({ name: c, type: "" }))}
                    />
                  </Suspense>
                </div>
              )}
            </div>
          ) : section === "proposals" ? (
            <Proposals list={proposals} onChanged={() => void load()} />
          ) : section === "glossary" ? (
            <Glossary connId={tab.connId} database={tab.database} terms={data.terms} onChanged={() => void load()} />
          ) : (
            <Examples connId={tab.connId} database={tab.database} examples={data.examples} onChanged={() => void load()} />
          )}
        </div>
      </div>
      {mdImport && (
        <MdImportPanel
          preview={mdImport}
          onClose={() => setMdImport(null)}
          onDone={(n) => {
            setMdImport(null);
            setNotice({ text: tr("notes.importedItems", { n }) });
            void load();
          }}
        />
      )}
    </div>
  );
}

function NavItem({ active, onClick, icon, label, count, highlight }: { active: boolean; onClick: () => void; icon: React.ReactNode; label: string; count?: number; highlight?: boolean }) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={cn(
        "flex items-center gap-2 rounded-md px-2 py-1.5 text-left [&_svg]:size-3.5 [&_svg]:text-muted-foreground",
        active ? "bg-selection font-medium" : "hover:bg-hover",
      )}
    >
      {icon}
      <span className="min-w-0 flex-1 truncate">{label}</span>
      {!!count && (
        <span className={cn("rounded-full px-1.5 text-[11px] tabular-nums", highlight ? "bg-primary text-primary-foreground" : "text-muted-foreground")}>{count}</span>
      )}
    </button>
  );
}

function Stat({ label, value, sub, tone }: { label: string; value: string; sub?: string; tone?: "warning" }) {
  return (
    <div className="min-w-0 rounded-md border border-border px-2.5 py-1.5">
      <div className="truncate text-[11px] text-muted-foreground">{label}</div>
      <div className={cn("truncate text-[15px] font-semibold tabular-nums", tone === "warning" && "text-warning")}>{value}</div>
      {sub && <div className="truncate text-[11px] text-faint-foreground">{sub}</div>}
    </div>
  );
}

// ---- Proposals ---------------------------------------------------------------------------------

function time(at: number) {
  return new Date(at).toLocaleString(locale(), {
    month: "numeric",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
  });
}

function valuesText(v: ValueNote[] | undefined) {
  return (v ?? []).map((x) => `${x.value}=${x.label}`).join("\n");
}

function parseValues(s: string): ValueNote[] {
  return s
    .split("\n")
    .map((l) => l.trim())
    .filter(Boolean)
    .map((l) => {
      const i = l.search(/[=\uFF1D]/);
      return i < 0 ? { value: l, label: "" } : { value: l.slice(0, i).trim(), label: l.slice(i + 1).trim() };
    });
}

function Proposals({ list, onChanged }: { list: ProposalView[]; onChanged: () => void }) {
  const [editing, setEditing] = useState<string | null>(null);
  const [edit, setEdit] = useState<Record<string, string>>({});
  useLocalDraft(editing !== null, tr("notes.draftProposal"));
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);

  const run = async (f: () => Promise<void>) => {
    setBusy(true);
    setErr(null);
    try {
      await f();
      onChanged();
    } catch (e) {
      setErr((e as DbError).message);
    } finally {
      setBusy(false);
    }
  };

  const startEdit = (p: ProposalView) => {
    setEditing(p.id);
    const e: Record<string, string> = {};
    for (const d of proposalDiff(p)) e[d.key] = d.key === "values" ? valuesText(p.fields.values) : d.key === "tables" ? (p.fields.tables ?? []).join(", ") : d.new;
    setEdit(e);
  };

  const edited = (p: ProposalView): Fields => {
    const f: Fields = {};
    for (const d of proposalDiff(p)) {
      const v = edit[d.key] ?? "";
      if (d.key === "values") f.values = parseValues(v);
      else if (d.key === "tables")
        f.tables = v
          .split(/[,\uFF0C\u3001\s]+/)
          .map((x) => x.trim())
          .filter(Boolean);
      else (f as Record<string, string>)[d.key] = v;
    }
    return f;
  };

  if (!list.length) {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-1 text-xs text-muted-foreground">
        <Inbox className="size-5" />
        {tr("notes.noPendingSuggestions")}<span className="text-faint-foreground">{tr("notes.notesAIAgentProposesPropose")}</span>
      </div>
    );
  }
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex h-9 shrink-0 items-center gap-2 border-b border-border px-3 text-xs">
        <span className="text-muted-foreground">{tr("notes.suggestionsNotesDontChangeUntil", { listCount: list.length })}</span>
        {err && <span className="truncate text-destructive">{err}</span>}
        <div className="ml-auto flex gap-1">
          <Button
            variant="ghost"
            size="sm"
            disabled={busy}
            onClick={async () => {
              if (await confirmAction({ title: tr("notes.rejectAll"), message: tr("notes.rejectTheseSuggestions", { listCount: list.length }), tone: "danger", confirmLabel: tr("notes.rejectAll") }))
                void run(() => notesApi.reject(list.map((p) => p.id)));
            }}
          >
            <X />
            {tr("notes.rejectAll")}</Button>
          <Button
            size="sm"
            disabled={busy}
            onClick={async () => {
              if (await confirmAction({ title: tr("notes.acceptAll"), message: tr("notes.writeAllSuggestionsIntoNotes", { listCount: list.length }), confirmLabel: tr("notes.acceptAll") }))
                void run(() => notesApi.accept(list.map((p) => p.id)));
            }}
          >
            <Check />
            {tr("notes.acceptAll")}</Button>
        </div>
      </div>
      <div className="min-h-0 flex-1 overflow-auto p-3">
        {list.map((p) => {
          const diff = proposalDiff(p);
          const isEditing = editing === p.id;
          return (
            <div key={p.id} className="mb-3 rounded-md border border-border">
              <div className="flex items-center gap-2 border-b border-border bg-muted/40 px-3 py-1.5 text-xs">
                <Bot className="size-3.5 text-muted-foreground" />
                <span className="font-medium">{p.label}</span>
                <span className="text-muted-foreground">
                  {p.client} · {time(p.createdAt)}
                </span>
                <div className="ml-auto flex gap-1">
                  <Button variant="ghost" size="sm" disabled={busy} onClick={() => void run(() => notesApi.reject([p.id]))}>
                    <X />
                    {tr("notes.reject")}</Button>
                  {isEditing ? (
                    <>
                      <Button variant="ghost" size="sm" disabled={busy} onClick={() => setEditing(null)}>
                        {tr("notes.cancelEditing")}</Button>
                      <Button size="sm" disabled={busy} onClick={() => void run(async () => (await notesApi.accept([p.id], edited(p)), setEditing(null)))}>
                        <Check />
                        {tr("notes.saveAccept")}</Button>
                    </>
                  ) : (
                    <>
                      <Button variant="ghost" size="sm" disabled={busy} onClick={() => startEdit(p)}>
                        <Pencil />
                        {tr("notes.editAccept")}</Button>
                      <Button size="sm" disabled={busy} onClick={() => void run(() => notesApi.accept([p.id]))}>
                        <Check />
                        {tr("notes.accept")}</Button>
                    </>
                  )}
                </div>
              </div>
              {p.reason && <div className="border-b border-border px-3 py-1 text-xs text-muted-foreground">{tr("notes.reason", { reason: p.reason })}</div>}
              <div className="grid grid-cols-[80px_1fr_1fr] text-xs">
                <span className="border-b border-border px-3 py-1 text-muted-foreground" />
                <span className="border-b border-border px-3 py-1 text-muted-foreground">{tr("grid.now")}</span>
                <span className="border-b border-border px-3 py-1 text-muted-foreground">{tr("notes.suggested")}</span>
                {diff.map((d) => (
                  <div key={d.key} className="contents">
                    <span className="px-3 py-1.5 text-muted-foreground">{d.label}</span>
                    <span className={cn("px-3 py-1.5 whitespace-pre-wrap", d.old && d.old !== d.new && "bg-destructive/10")}>
                      {d.old ? (
                        lineDiff(d.old, d.new).old.map((l, k) => (
                          <span key={k} className={cn("block", l.changed && "line-through decoration-destructive/60")}>
                            {l.text || "\u00a0"}
                          </span>
                        ))
                      ) : (
                        <span className="text-faint-foreground">{tr("grid.empty")}</span>
                      )}
                    </span>
                    {isEditing ? (
                      <span className="px-2 py-1">
                        <textarea
                          value={edit[d.key] ?? ""}
                          onChange={(e) => setEdit((x) => ({ ...x, [d.key]: e.target.value }))}
                          rows={d.key === "values" || d.key === "text" || d.key === "sql" ? 3 : 1}
                          spellCheck={false}
                          className="w-full resize-y rounded border border-border bg-transparent px-1.5 py-1 text-xs outline-none focus:border-primary"
                          placeholder={d.key === "values" ? tr("notes.onePerLineValueMeaning") : undefined}
                        />
                      </span>
                    ) : (
                      <span className={cn("px-3 py-1.5 whitespace-pre-wrap", d.old !== d.new && "bg-success/10")}>
                        {d.new ? (
                          lineDiff(d.old, d.new).new.map((l, k) => (
                            <span key={k} className={cn("block", d.old && l.changed && "font-medium text-success")}>
                              {l.text || "\u00a0"}
                            </span>
                          ))
                        ) : (
                          <span className="text-faint-foreground">{tr("grid.empty")}</span>
                        )}
                      </span>
                    )}
                  </div>
                ))}
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}

// ---- Glossary ----------------------------------------------------------------------------------

function Glossary({ connId, database, terms, onChanged }: { connId: string; database: string; terms: Term[]; onChanged: () => void }) {
  const [draft, setDraft] = useState<Term | null>(null);
  useLocalDraft(draft !== null, tr("notes.draftTerm"));
  const [err, setErr] = useState<string | null>(null);
  const save = async () => {
    if (!draft) return;
    setErr(null);
    try {
      await notesApi.saveTerm(connId, database, draft);
      setDraft(null);
      onChanged();
    } catch (e) {
      setErr((e as DbError).message);
    }
  };
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex h-9 shrink-0 items-center gap-2 border-b border-border px-3 text-xs">
        <span className="text-muted-foreground">{tr("notes.termsMetricDefinitionsNameOne")}</span>
        <Button className="ml-auto" size="sm" onClick={() => setDraft({ id: "", name: "", definition: "", sql: "", tables: [] })}>
          <Plus />
          {tr("notes.newTerm")}</Button>
      </div>
      <div className="min-h-0 flex-1 overflow-auto p-3">
        {draft && (
          <div className="mb-3 flex flex-col gap-1.5 rounded-md border border-primary/50 p-3 text-xs">
            <input
              autoFocus
              value={draft.name}
              placeholder={tr("notes.nameLikeGMVActiveUsers")}
              onChange={(e) => setDraft({ ...draft, name: e.target.value })}
              className="h-7 rounded border border-border bg-transparent px-2 text-[13px] font-medium outline-none focus:border-primary"
            />
            <input
              value={draft.definition}
              placeholder={tr("notes.oneSentenceDefinition")}
              onChange={(e) => setDraft({ ...draft, definition: e.target.value })}
              className="h-7 rounded border border-border bg-transparent px-2 outline-none focus:border-primary"
            />
            <textarea
              value={draft.sql ?? ""}
              placeholder={tr("notes.sqlOptional")}
              rows={3}
              spellCheck={false}
              onChange={(e) => setDraft({ ...draft, sql: e.target.value })}
              className="resize-y rounded border border-border bg-transparent px-2 py-1 font-mono outline-none focus:border-primary"
            />
            <input
              value={(draft.tables ?? []).join(", ")}
              placeholder={tr("notes.relatedTablesSeparatedCommas")}
              spellCheck={false}
              onChange={(e) => setDraft({ ...draft, tables: e.target.value.split(/[,\uFF0C\u3001]/).map((x) => x.trim()) })}
              className="h-7 rounded border border-border bg-transparent px-2 font-mono outline-none focus:border-primary"
            />
            {err && <span className="text-destructive">{err}</span>}
            <div className="flex justify-end gap-1">
              <Button variant="ghost" size="sm" onClick={() => setDraft(null)}>
                {tr("tabs.cancel")}</Button>
              <Button size="sm" disabled={!draft.name.trim()} onClick={() => void save()}>
                {tr("tabs.save")}</Button>
            </div>
          </div>
        )}
        {!terms.length && !draft && <div className="p-6 text-center text-xs text-muted-foreground">{tr("notes.noTermsYet")}</div>}
        {terms.map((t) => (
          <div key={t.id} className="group mb-2 rounded-md border border-border px-3 py-2 text-xs">
            <div className="flex items-center gap-2">
              <span className="text-[13px] font-medium">{t.name}</span>
              <span className="text-muted-foreground">{t.definition}</span>
              <div className="ml-auto flex gap-0.5 opacity-0 group-hover:opacity-100">
                <Button variant="ghost" size="icon-sm" title={tr("common.edit")} onClick={() => setDraft({ ...t, tables: [...(t.tables ?? [])] })}>
                  <Pencil />
                </Button>
                <Button
                  variant="ghost"
                  size="icon-sm"
                  title={tr("users.deleteVerb")}
                  onClick={async () => {
                    if (await confirmAction({ title: tr("notes.deleteTerm"), message: tr("notes.delete", { name: t.name }), tone: "danger", confirmLabel: tr("users.deleteVerb") })) {
                      await notesApi.deleteTerm(connId, database, t.id).catch(() => {});
                      onChanged();
                    }
                  }}
                >
                  <Trash2 />
                </Button>
              </div>
            </div>
            {t.sql && <pre className="selectable mt-1 rounded bg-muted px-2 py-1 font-mono text-[11.5px] whitespace-pre-wrap">{t.sql}</pre>}
            {!!t.tables?.length && <div className="mt-1 font-mono text-[11px] text-muted-foreground">{tr("notes.relatedTablesTables", { tables: t.tables.join(tr("common.listSep")) })}</div>}
          </div>
        ))}
      </div>
    </div>
  );
}

// ---- Examples ----------------------------------------------------------------------------------

function Examples({ connId, database, examples, onChanged }: { connId: string; database: string; examples: Example[]; onChanged: () => void }) {
  const [editing, setEditing] = useState<Example | null>(null);
  useLocalDraft(editing !== null, tr("notes.draftExample"));
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex h-9 shrink-0 items-center border-b border-border px-3 text-xs text-muted-foreground">
        {tr("notes.aiAgentUsesTheseExamples")}</div>
      <div className="min-h-0 flex-1 overflow-auto p-3">
        {!examples.length && <div className="p-6 text-center text-xs text-muted-foreground">{tr("notes.noExampleQueriesYet")}</div>}
        {examples.map((e) => (
          <div key={e.id} className="group mb-2 rounded-md border border-border px-3 py-2 text-xs">
            <div className="flex items-center gap-2">
              <span className="text-[13px] font-medium">{e.title}</span>
              {e.favoriteId && <span className="text-[11px] text-faint-foreground">{tr("notes.favorites")}</span>}
              <div className="ml-auto flex gap-0.5 opacity-0 group-hover:opacity-100">
                <Button variant="ghost" size="icon-sm" title={tr("notes.editDescription")} onClick={() => setEditing({ ...e })}>
                  <Pencil />
                </Button>
                <Button
                  variant="ghost"
                  size="icon-sm"
                  title={tr("notes.stopUsingExample")}
                  onClick={async () => {
                    await notesApi.deleteExample(connId, database, e.id).catch(() => {});
                    onChanged();
                  }}
                >
                  <Trash2 />
                </Button>
              </div>
            </div>
            {editing?.id === e.id ? (
              <div className="mt-1 flex items-center gap-1">
                <input
                  autoFocus
                  value={editing.note ?? ""}
                  placeholder={tr("notes.oneSentenceWhatQuestionQuery")}
                  onChange={(x) => setEditing({ ...editing, note: x.target.value })}
                  className="h-7 min-w-0 flex-1 rounded border border-border bg-transparent px-2 outline-none focus:border-primary"
                />
                <Button
                  size="sm"
                  onClick={async () => {
                    await notesApi.saveExample(connId, database, editing).catch(() => {});
                    setEditing(null);
                    onChanged();
                  }}
                >
                  {tr("tabs.save")}</Button>
              </div>
            ) : (
              e.note && <div className="mt-0.5 text-muted-foreground">{e.note}</div>
            )}
            <pre className="selectable mt-1 max-h-40 overflow-auto rounded bg-muted px-2 py-1 font-mono text-[11.5px] whitespace-pre-wrap">{e.sql}</pre>
          </div>
        ))}
      </div>
    </div>
  );
}

// ---- Markdown import ---------------------------------------------------------------------------

function MdImportPanel({ preview, onClose, onDone }: { preview: MdImportPreview; onClose: () => void; onDone: (n: number) => void }) {
  const [take, setTake] = useState<Set<number>>(new Set());
  useLocalDraft(true, tr("notes.draftMdImport"));
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const toggle = (c: Conflict) =>
    setTake((s) => {
      const n = new Set(s);
      if (n.has(c.index)) n.delete(c.index);
      else n.add(c.index);
      return n;
    });
  return (
    <div className="absolute inset-0 z-20 flex items-center justify-center bg-black/30">
      <div className="flex max-h-[80%] w-[720px] max-w-[92%] flex-col rounded-lg border border-border bg-background shadow-xl">
        <div className="border-b border-border px-4 py-3">
          <div className="text-[14px] font-semibold">{tr("notes.importNotes")}</div>
          <div className="mt-0.5 text-xs text-muted-foreground">
            {tr("notes.newSame", { added: preview.added, same: preview.same, conflicts: preview.conflicts.length ? tr("notes.differNowChooseWhichSide", { conflictsCount: preview.conflicts.length }) : "" })}
          </div>
        </div>
        <div className="min-h-0 flex-1 overflow-auto p-3">
          {preview.conflicts.map((c) => {
            const theirs = take.has(c.index);
            return (
              <div key={c.index} className="mb-2 rounded-md border border-border text-xs">
                <div className="border-b border-border bg-muted/40 px-3 py-1 font-medium">{c.label}</div>
                <div className="grid grid-cols-2">
                  <button
                    type="button"
                    onClick={() => theirs && toggle(c)}
                    className={cn("border-r border-border px-3 py-2 text-left whitespace-pre-wrap", !theirs ? "bg-primary/10 ring-1 ring-primary ring-inset" : "opacity-60 hover:opacity-100")}
                  >
                    <div className="mb-1 text-[11px] text-muted-foreground">{tr("notes.keepCurrent")}</div>
                    {c.mine || <span className="text-faint-foreground">{tr("grid.empty")}</span>}
                  </button>
                  <button
                    type="button"
                    onClick={() => !theirs && toggle(c)}
                    className={cn("px-3 py-2 text-left whitespace-pre-wrap", theirs ? "bg-primary/10 ring-1 ring-primary ring-inset" : "opacity-60 hover:opacity-100")}
                  >
                    <div className="mb-1 text-[11px] text-muted-foreground">{tr("notes.useFiles")}</div>
                    {c.theirs || <span className="text-faint-foreground">{tr("grid.empty")}</span>}
                  </button>
                </div>
              </div>
            );
          })}
          {!preview.conflicts.length && <div className="p-4 text-center text-xs text-muted-foreground">{tr("notes.noConflictsNewItemsAdded", { added: preview.added })}</div>}
        </div>
        <div className="flex items-center gap-2 border-t border-border px-4 py-2.5">
          {err && <span className="truncate text-xs text-destructive">{err}</span>}
          {preview.conflicts.length > 1 && (
            <>
              <Button variant="ghost" size="sm" onClick={() => setTake(new Set())}>
                {tr("notes.keepAllCurrent")}</Button>
              <Button variant="ghost" size="sm" onClick={() => setTake(new Set(preview.conflicts.map((c) => c.index)))}>
                {tr("notes.useAllFile")}</Button>
            </>
          )}
          <div className="ml-auto flex gap-2">
            <Button variant="secondary" onClick={onClose} disabled={busy}>
              {tr("tabs.cancel")}</Button>
            <Button
              disabled={busy}
              onClick={async () => {
                setBusy(true);
                setErr(null);
                try {
                  onDone(await notesApi.importMdApply(preview.token, [...take]));
                } catch (e) {
                  setErr((e as DbError).message);
                  setBusy(false);
                }
              }}
            >
              {busy && <Loader2 className="animate-spin" />}
              {tr("transfer.import")}</Button>
          </div>
        </div>
      </div>
    </div>
  );
}
