import {
  Activity,
  ArchiveRestore,
  AlignLeft,
  ArrowUpRight,
  BookOpen,
  Bot,
  Braces,
  Camera,
  Check,
  Database,
  Diff,
  Download,
  Eye,
  FileCode2,
  FileInput,
  FileOutput,
  FolderOpen,
  GitCompareArrows,
  History,
  LayoutGrid,
  Layers,
  CircleArrowUp,
  LifeBuoy,
  ListChecks,
  ListEnd,
  ListTree,
  Network,
  NotebookText,
  PencilRuler,
  Plus,
  RefreshCw,
  Save,
  SearchCode,
  Settings,
  ShieldCheck,
  Sparkles,
  SquareTerminal,
  MessagesSquare,
  Stethoscope,
  Star,
  Table2,
  Timer,
  ToggleLeft,
  Undo2,
  Upload,
} from "lucide-react";
import { useEffect, useMemo, useState } from "react";

import { DbIcon } from "@/components/connection/DbIcon";
import { Command, CommandEmpty, CommandGroup, CommandInput, CommandItem, CommandList } from "@/components/ui/command";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";
import { type CommandId, designPlace, runCommand, SHORTCUT_LABELS } from "@/lib/commands";
import { isDesignable } from "@/lib/designable";
import { datagenBlocked } from "@/lib/datagenGuard";
import { insertStatement } from "@/lib/library";
import { firstLines, searchBrief } from "@/lib/notes";
import { keys } from "@/lib/keys";
import { allLoadedTables, nodeKey, useConnections } from "@/stores/connections";
import { useFavorites } from "@/stores/favorites";
import { useNovice } from "@/stores/novice";
import { useNotes } from "@/stores/notes";
import { datagenPlace } from "@/stores/transfers";
import { hasTx, txOpen, unsavedCount, useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import { tr, trx } from "@/i18n";

/** ⌘K: jump to a table, new query, new connection. */
/** What simple mode lists in ⌘K without searching (docs/novice.md); everything else appears
 *  when searched for, marked 专业. Edits and transactions already under way always show. */
const SIMPLE_COMMANDS = new Set<CommandId>([
  "db_notes",
  "qa",
  "health_check",
  "find_in_database",
  "backup_restore",
  "glossary",
  "toggle_simple_mode",
  "more_features",
  "settings",
  "report_problem",
  "check_updates",
  "open_project",
  "refresh",
  "follow_link",
  "save_edits",
  "preview_edits",
  "discard_edits",
  "add_row",
  "tx_commit",
  "tx_rollback",
]);

function ProBadge() {
  return <span className="ml-1.5 rounded border border-border px-1 text-[10px] leading-4 text-faint-foreground">{tr("novice.proBadge")}</span>;
}

export function CommandPalette() {
  const open = useUi((s) => s.paletteOpen);
  const setOpen = useUi((s) => s.setPaletteOpen);
  const tablesState = useConnections((s) => s.tables);
  const configs = useConnections((s) => s.configs);

  // Make sure connected profiles have their default database's tables loaded.
  useEffect(() => {
    if (!open) return;
    const c = useConnections.getState();
    for (const cfg of c.configs) {
      if (c.status[cfg.id]?.state !== "connected") continue;
      const db = c.defaultDatabase(cfg.id);
      if (db && !c.expanded[nodeKey.db(cfg.id, db)]) void c.expandDatabase(cfg.id, db);
    }
  }, [open]);

  const tables = useMemo(() => (open ? allLoadedTables() : []), [open, tablesState]);
  const byId = useMemo(() => Object.fromEntries(configs.map((c) => [c.id, c])), [configs]);
  const favorites = useFavorites((s) => s.list);
  const active = useTabs((s) => s.tabs.find((t) => t.id === s.activeId));

  useEffect(() => {
    if (open && !useFavorites.getState().loaded) void useFavorites.getState().load();
  }, [open]);

  const [search, setSearch] = useState("");
  useEffect(() => {
    if (!open) setSearch("");
  }, [open]);

  const close = () => setOpen(false);
  const query = active?.kind === "query" ? active : null;
  const table = active?.kind === "table" ? active : null;
  const unsaved = unsavedCount(active);
  const txTab = hasTx(active) ? active : null;
  const editor = active && (active.kind === "query" || active.kind === "mongo" || active.kind === "redisConsole");
  const sqlTab = active && (active.kind === "query" || active.kind === "table");
  const dataTab = sqlTab || active?.kind === "collection" || active?.kind === "mongo";
  const status = useConnections((s) => s.status);
  const designable = (connId: string | undefined) => !!connId && isDesignable(byId[connId]?.kind) && status[connId]?.state === "connected";
  // Mirrors openDesigner: the active tab's table, else the sidebar's; new tables go where the sidebar points.
  const designTarget = open ? designPlace(false) : null;
  const newTarget = open ? designPlace(true) : null;
  const datagenTarget = open ? datagenPlace() : null;
  const datagenReason = datagenTarget ? datagenBlocked(byId[datagenTarget.connId]) : null;
  const simple = useNovice((s) => s.mode === "simple");
  const novEditing = useNovice((s) => s.editing);
  const searching = search.trim() !== "";
  const commands: {
    id: CommandId;
    label: string;
    keywords: string;
    icon: React.ReactNode;
    show?: boolean;
    /** Shown greyed out with this reason. */
    disabled?: string | null;
  }[] = [
    {
      id: "new_table",
      label: tr("sidebar.newTable"),
      keywords: tr("palette.newCreateTableDesign"),
      icon: <PencilRuler />,
      show: designable(newTarget?.connId),
    },
    {
      id: "design_table",
      label: designTarget?.table ? tr("palette.designTable", { table: designTarget.table }) : tr("sidebar.designTable"),
      keywords: tr("palette.designAlterTableStructureColumns"),
      icon: <PencilRuler />,
      show: !!designTarget?.table && designable(designTarget.connId) && active?.kind !== "design",
    },
    {
      id: "er_diagram",
      label: designTarget?.table
        ? tr("palette.erDiagramCentered", { table: designTarget.table })
        : tr("palette.erDiagram", { location: designTarget?.database ? ` · ${[designTarget.database, designTarget.schema].filter(Boolean).join(".")}` : "" }),
      keywords: tr("palette.erErdDiagramRelationsForeign"),
      icon: <Network />,
      show: designable(designTarget?.connId),
    },
    {
      id: "schema_diff",
      label: tr("palette.compareSchemas"),
      keywords: tr("palette.schemaDiffCompareStructureSync"),
      icon: <GitCompareArrows />,
      show: true,
    },
    {
      id: "data_diff",
      label: tr("palette.compareData"),
      keywords: tr("palette.dataDiffCompareRowsSync"),
      icon: <Diff />,
      show: true,
    },
    {
      id: "save_schema_snapshot",
      label: tr("sidebar.saveSchemaSnapshot"),
      keywords: tr("palette.schemaSnapshotSaveStructureBackup"),
      icon: <Camera />,
      show: true,
    },
    {
      id: "schema_snapshots",
      label: tr("layout.schemaSnapshots"),
      keywords: tr("palette.schemaSnapshotsListRestoreCompare"),
      icon: <Layers />,
      show: true,
    },
    {
      id: "schedules",
      label: tr("layout.scheduledTasks"),
      keywords: tr("palette.scheduleScheduledTasksCronTimer"),
      icon: <Timer />,
      show: true,
    },
    {
      id: "db_notes",
      label: tr("sidebar.databaseNotes"),
      keywords: tr("palette.notesDocsGlossaryTermsComments"),
      icon: <NotebookText />,
      show: configs.length > 0,
    },
    {
      id: "qa",
      label: tr("qa.paletteCommand"),
      keywords: tr("qa.paletteCommandKeywords"),
      icon: <MessagesSquare />,
      show: configs.length > 0,
    },
    {
      id: "health_check",
      label: tr("health.paletteCommand"),
      keywords: tr("health.paletteCommandKeywords"),
      icon: <Stethoscope />,
      show: configs.length > 0,
    },
    {
      id: "find_in_database",
      label: tr("find.paletteCommand"),
      keywords: tr("find.paletteCommandKeywords"),
      icon: <SearchCode />,
      show: configs.length > 0,
    },
    {
      id: "agent_activity",
      label: tr("layout.agentActivity"),
      keywords: tr("palette.aiAgentMcpClaudeCursor"),
      icon: <Bot />,
      show: true,
    },
    { id: "run_all", label: tr("palette.runAll"), keywords: tr("palette.runAllExecute"), icon: <ListEnd />, show: !!query },
    {
      id: "explain",
      label: tr("palette.explainEstimate"),
      keywords: tr("palette.explainPlanQueryPlanEstimate"),
      icon: <ListTree />,
      show: !!query || active?.kind === "mongo",
    },
    {
      id: "explain_analyze",
      label: tr("palette.explainAnalyzeRunsMeasures"),
      keywords: tr("palette.explainAnalyzeExecutionStatsPlanTimi"),
      icon: <ListTree />,
      show: !!query || active?.kind === "mongo",
    },
    {
      id: "ai_ask",
      label: tr("palette.askAI"),
      keywords: tr("palette.aiClaudeLlmGenerateNatural"),
      icon: <Sparkles />,
      show: !!query || active?.kind === "mongo",
    },
    {
      id: "ai_explain",
      label: tr("palette.askAIExplainStatement"),
      keywords: tr("palette.aiClaudeExplainSqlUnderstand"),
      icon: <Sparkles />,
      show: !!query || active?.kind === "mongo",
    },
    {
      id: "ai_slow",
      label: tr("palette.askAIWhySlow"),
      keywords: tr("palette.aiClaudeSlowPerformancePlan"),
      icon: <Sparkles />,
      show: !!query,
    },
    {
      id: "sql_check",
      label: tr("palette.checkSQL"),
      keywords: tr("palette.lintCheckReviewJoinNull"),
      icon: <ListChecks />,
      show: !!query,
    },
    { id: "format_sql", label: tr("palette.formatSQL"), keywords: tr("palette.formatBeautifyPretty"), icon: <AlignLeft />, show: !!query },
    { id: "tx_commit", label: tr("palette.commitTransaction"), keywords: "commit transaction", icon: <Check />, show: txOpen(active) && active.tx?.status !== "failed" },
    { id: "tx_rollback", label: tr("palette.rollBackTransaction"), keywords: "rollback transaction", icon: <Undo2 />, show: txOpen(active) },
    {
      id: "toggle_commit_mode",
      label: txTab?.commitMode === "manual" ? tr("palette.switchAutoCommit") : tr("palette.switchManualCommit"),
      keywords: tr("palette.autocommitManualCommitMode"),
      icon: <ToggleLeft />,
      show: !!txTab,
    },
    { id: "save_edits", label: tr("palette.saveChanges", { unsaved }), keywords: tr("palette.saveChangesKeywords"), icon: <Save />, show: unsaved > 0 },
    { id: "preview_edits", label: tr("palette.previewSQL"), keywords: tr("palette.previewSqlStatements"), icon: <FileCode2 />, show: unsaved > 0 },
    { id: "discard_edits", label: tr("palette.discardAllChanges"), keywords: tr("palette.discardRevertUndo"), icon: <Undo2 />, show: unsaved > 0 },
    { id: "add_row", label: tr("palette.addRow"), keywords: tr("palette.addInsertRowNew"), icon: <Plus />, show: !!table?.meta && !table.meta.readOnly && (!simple || !!novEditing[table.id]) },
    {
      id: "follow_link",
      label: tr("palette.goLinkedRow"),
      keywords: tr("palette.foreignKeyFollowJumpReference"),
      icon: <ArrowUpRight />,
      show: !!table && (table.meta?.columns.length ?? 0) > 0,
    },
    {
      id: "toggle_chart",
      label: tr("palette.gridChart"),
      keywords: tr("palette.chartGraphPlotVisualizeLine"),
      icon: <Activity />,
      show: active?.kind === "query" || active?.kind === "mongo" || active?.kind === "table" || active?.kind === "collection",
    },
    { id: "refresh", label: tr("sidebar.refresh"), keywords: tr("palette.refreshReload"), icon: <RefreshCw />, show: !!table || (active?.kind === "design" && !active.isNew) },
    { id: "export", label: tr("sidebar.export"), keywords: tr("palette.exportCsvExcelXlsxJson"), icon: <Download />, show: !!dataTab },
    { id: "import_data", label: tr("sidebar.importData"), keywords: tr("palette.importCsvExcelXlsxJson"), icon: <Upload />, show: !!dataTab },
    { id: "run_sql_file", label: tr("sidebar.runSQLFile"), keywords: tr("palette.runSqlFileScript"), icon: <FileInput />, show: !!sqlTab },
    { id: "dump_database", label: tr("sidebar.dumpDatabase"), keywords: tr("palette.dumpBackupExportDatabase"), icon: <Database />, show: !!sqlTab },
    {
      id: "generate_data",
      label: tr("sidebar.generateTestData"),
      keywords: tr("palette.generateTestDataFakeMock"),
      icon: <Sparkles />,
      show: !!datagenTarget,
      disabled: datagenReason,
    },
    { id: "export_connections", label: tr("sidebar.exportConnections"), keywords: tr("palette.exportConnectionsBackupMigrateDbconn"), icon: <FileOutput /> },
    { id: "import_connections", label: tr("sidebar.importConnections"), keywords: tr("palette.importConnectionsRestoreMigrateDbcon"), icon: <FileInput /> },
    { id: "open_project", label: tr("project.openProjectFolder"), keywords: tr("project.openProjectKeywords"), icon: <FolderOpen /> },
    { id: "history", label: tr("palette.queryHistory"), keywords: tr("palette.historyLog"), icon: <History /> },
    { id: "favorites", label: tr("palette.favorites"), keywords: tr("palette.favoritesSavedSnippets"), icon: <Star /> },
    { id: "save_favorite", label: tr("palette.saveStatementFavorites"), keywords: tr("palette.saveFavorite"), icon: <Star />, show: !!editor },
    { id: "settings", label: tr("palette.settings"), keywords: tr("palette.settingsPreferencesHistoryLanguage"), icon: <Settings /> },
    { id: "check_updates", label: tr("update.paletteCommand"), keywords: tr("update.paletteCommandKeywords"), icon: <CircleArrowUp /> },
    { id: "report_problem", label: tr("report.paletteCommand"), keywords: tr("report.paletteCommandKeywords"), icon: <LifeBuoy /> },
    // 新手界面 (1.15.0)
    { id: "backup_restore", label: tr("backup.heading"), keywords: tr("novice.paletteBackupKeywords"), icon: <ArchiveRestore />, show: simple && configs.length > 0 },
    { id: "glossary", label: tr("novice.glossaryTitle"), keywords: tr("novice.paletteGlossaryKeywords"), icon: <BookOpen /> },
    {
      id: "toggle_simple_mode",
      label: simple ? tr("novice.switchToFull") : tr("novice.switchToSimple"),
      keywords: tr("novice.paletteModeKeywords"),
      icon: <LayoutGrid />,
    },
    { id: "more_features", label: tr("novice.moreLink"), keywords: tr("novice.paletteMoreKeywords"), icon: <LayoutGrid />, show: simple },
  ];
  // Simple mode: what it exposes is listed as usual; the rest only when searching, marked 专业.
  const shownCommands = commands
    .filter((c) => c.show !== false && (!simple || searching || SIMPLE_COMMANDS.has(c.id)))
    .map((c) => ({ ...c, pro: simple && !SIMPLE_COMMANDS.has(c.id) }))
    .sort((a, b) => Number(a.pro) - Number(b.pro));

  // ER diagrams: of each database / schema with loaded tables, and centred on each table.
  const erTables = tables.filter((t) => t.kind === "table" && designable(t.connId));
  const erScopes = [...new Map(erTables.map((t) => [`${t.connId}\u0001${t.table.database}\u0001${t.table.schema ?? ""}`, { connId: t.connId, database: t.table.database, schema: t.table.schema ?? null }])).values()];

  // Notes: the databases whose tables are loaded (their short notes load on first open).
  const noteScopes = useMemo(
    () => [...new Map(tables.map((t) => [`${t.connId}\u0000${t.table.database}`, { connId: t.connId, database: t.table.database }])).values()],
    [tables],
  );
  const briefs = useNotes((s) => s.briefs);
  useEffect(() => {
    if (!open) return;
    for (const sc of noteScopes) useNotes.getState().brief(sc.connId, sc.database);
  }, [open, noteScopes]);
  const tableNote = (connId: string, database: string, schema: string | null | undefined, name: string) =>
    briefs[`${connId}\u0000${database}`]?.table(schema ?? null, name)?.text;
  const noteHits = useMemo(() => {
    if (!open || !search.trim()) return [];
    return noteScopes.flatMap((sc) => {
      const b = briefs[`${sc.connId}\u0000${sc.database}`];
      return b ? searchBrief(b.brief, search, 12).map((h) => ({ ...h, ...sc })) : [];
    });
  }, [open, search, noteScopes, briefs]);

  return (
    <Dialog open={open} onOpenChange={setOpen}>
      <DialogContent className="top-[18%] max-w-[560px] translate-y-0 overflow-hidden p-0" hideClose>
        <DialogTitle className="sr-only">{tr("layout.commandPalette")}</DialogTitle>
        <DialogDescription className="sr-only">{tr("palette.searchTablesCommands")}</DialogDescription>
        <Command loop>
          <CommandInput placeholder={tr("palette.goTableCollectionTypeCommand")} value={search} onValueChange={setSearch} />
          <CommandList>
            <CommandEmpty>{tr("palette.noResults")}</CommandEmpty>
            <CommandGroup heading={tr("palette.commands")}>
              {(!simple || searching) && (
              <CommandItem
                value={tr("palette.newQuery")}
                onSelect={() => {
                  close();
                  runCommand("new_query");
                }}
              >
                <SquareTerminal />
                {trx("palette.newQueryShortcut", { shortcut: <span className="ml-auto text-xs opacity-60">{keys("⌘T")}</span> })}
                {simple && <ProBadge />}
              </CommandItem>
              )}
              <CommandItem
                value={tr("palette.newConnection")}
                onSelect={() => {
                  close();
                  useUi.getState().openNewConnection();
                }}
              >
                <Plus />
                {trx("palette.newConnectionShortcut", { shortcut: <span className="ml-auto text-xs opacity-60">{keys("⌘N")}</span> })}
              </CommandItem>
              {shownCommands.filter((c) => !c.pro).map((c) => (
                  <CommandItem
                    key={c.id}
                    value={`${c.label} ${c.keywords}`}
                    disabled={!!c.disabled}
                    onSelect={() => {
                      close();
                      runCommand(c.id);
                    }}
                  >
                    {c.icon}
                    {c.label}
                    {c.disabled && <span className="ml-auto text-xs">{c.disabled}</span>}
                    {SHORTCUT_LABELS[c.id] && <span className="ml-auto text-xs opacity-60">{SHORTCUT_LABELS[c.id]}</span>}
                  </CommandItem>
                ))}
              {(!simple || searching) && (
              <CommandItem
                value={tr("palette.trustedHostsKnownHostsSsh")}
                onSelect={() => {
                  close();
                  useUi.getState().openSettings("hosts");
                }}
              >
                <ShieldCheck />
                {tr("palette.trustedHosts")}
                {simple && <ProBadge />}
              </CommandItem>
              )}
            </CommandGroup>
            {favorites.length > 0 && (!simple || searching) && (
              <CommandGroup heading={simple ? tr("novice.proHeading", { name: tr("palette.favorites") }) : tr("palette.favorites")}>
                {favorites.map((f) => (
                  <CommandItem
                    key={f.id}
                    value={tr("palette.favorite", { name: f.name, folder: f.folder ?? "", statement: f.statement.slice(0, 300), id: f.id })}
                    onSelect={() => {
                      close();
                      insertStatement({ statement: f.statement, kind: f.kind, connId: f.connId ?? null });
                    }}
                  >
                    <Star className="fill-warning text-warning" />
                    <span className="truncate">{f.name}</span>
                    <span className="ml-auto flex min-w-0 items-center gap-1 truncate text-xs opacity-60">
                      <DbIcon kind={f.kind} className="size-3" muted />
                      {[f.folder, f.connId ? (byId[f.connId]?.name ?? f.connName) : tr("palette.global")].filter(Boolean).join(" · ")}
                    </span>
                  </CommandItem>
                ))}
              </CommandGroup>
            )}
            {tables.length > 0 && (
              <CommandGroup heading={tr("palette.goTableCollection")}>
                {tables.map(({ connId, table, kind }) => {
                  const cfg = byId[connId];
                  const path = [cfg?.name, table.database, table.schema].filter(Boolean).join(" / ");
                  return (
                    <CommandItem
                      key={`${connId}/${table.database}/${table.schema}/${table.name}`}
                      value={`${table.name} ${table.schema ?? ""} ${table.database} ${cfg?.name ?? ""} ${connId} ${firstLines(tableNote(connId, table.database, table.schema, table.name), 1, 60)}`}
                      onSelect={() => {
                        close();
                        useTabs.getState().openTable(connId, table);
                      }}
                    >
                      {kind === "view" ? <Eye /> : kind === "collection" || kind === "timeseries" ? <Braces /> : <Table2 />}
                      <span className="truncate">{table.name}</span>
                      <span className="ml-auto flex min-w-0 items-center gap-1 truncate text-xs opacity-60">
                        {cfg && <DbIcon kind={cfg.kind} className="size-3" muted />}
                        {path}
                      </span>
                    </CommandItem>
                  );
                })}
              </CommandGroup>
            )}
            {noteHits.length > 0 && (
              <CommandGroup heading={tr("palette.notes")}>
                {noteHits.map((h, i) => {
                  const name = h.term ? tr("palette.term", { name: h.term.name }) : h.column ? `${h.table!.name}.${h.column.name}` : h.table!.name;
                  return (
                    <CommandItem
                      key={`note/${h.connId}/${h.database}/${i}/${name}`}
                      value={tr("palette.notesSearch", { search, name, text: h.text, database: h.database, i })}
                      onSelect={() => {
                        close();
                        const kind = byId[h.connId]?.kind;
                        if (h.term || !h.table) useTabs.getState().openNotes(h.connId, h.database, "glossary");
                        else if (kind === "mongodb" || kind === "redis")
                          useTabs.getState().openNotes(h.connId, h.database, null, {
                            schema: null,
                            name: h.table.name,
                            kind: kind === "redis" ? "keyPattern" : "collection",
                          });
                        else
                          useTabs
                            .getState()
                            .openTable(h.connId, { database: h.database, schema: h.table.schema ?? null, name: h.table.name }, { view: "notes" });
                      }}
                    >
                      <NotebookText />
                      <span className="shrink-0">{name}</span>
                      <span className="min-w-0 truncate text-xs opacity-70">{h.text}</span>
                      <span className="ml-auto shrink-0 truncate text-xs opacity-60">{[byId[h.connId]?.name, h.database].join(" / ")}</span>
                    </CommandItem>
                  );
                })}
              </CommandGroup>
            )}
            {search.trim() && configs.length > 0 && (
              <CommandGroup heading={simple ? tr("novice.proHeading", { name: tr("sidebar.serverStatus") }) : tr("sidebar.serverStatus")}>
                {configs.map((cfg) => (
                  <CommandItem
                    key={`status/${cfg.id}`}
                    value={tr("palette.serverStatusActivitySessionsProcessl", { name: cfg.name, id: cfg.id })}
                    onSelect={() => {
                      close();
                      useTabs.getState().openStatus(cfg.id);
                    }}
                  >
                    <Activity />
                    <span className="truncate">{tr("palette.serverStatus", { name: cfg.name })}</span>
                    <span className="ml-auto flex items-center gap-1 text-xs opacity-60">
                      <DbIcon kind={cfg.kind} className="size-3" muted />
                      {status[cfg.id]?.state === "connected" ? tr("sidebar.connected") : ""}
                    </span>
                  </CommandItem>
                ))}
              </CommandGroup>
            )}
            {search.trim() && configs.length > 0 && (
              <CommandGroup heading={tr("qa.paletteCommand")}>
                {configs.filter((cfg) => cfg.kind !== "redis").map((cfg) => (
                  <CommandItem
                    key={`qa/${cfg.id}`}
                    value={tr("qa.paletteSearch", { name: cfg.name, id: cfg.id })}
                    onSelect={() => {
                      close();
                      useTabs.getState().openQa(cfg.id);
                    }}
                  >
                    <MessagesSquare />
                    <span className="truncate">{tr("qa.paletteItem", { name: cfg.name })}</span>
                    <span className="ml-auto flex items-center gap-1 text-xs opacity-60">
                      <DbIcon kind={cfg.kind} className="size-3" muted />
                    </span>
                  </CommandItem>
                ))}
              </CommandGroup>
            )}
            {search.trim() && configs.length > 0 && (
              <CommandGroup heading={tr("health.heading")}>
                {configs.map((cfg) => (
                  <CommandItem
                    key={`health/${cfg.id}`}
                    value={tr("health.paletteSearch", { name: cfg.name, id: cfg.id })}
                    onSelect={() => {
                      close();
                      useTabs.getState().openHealth(cfg.id);
                    }}
                  >
                    <Stethoscope />
                    <span className="truncate">{tr("health.paletteItem", { name: cfg.name })}</span>
                    <span className="ml-auto flex items-center gap-1 text-xs opacity-60">
                      <DbIcon kind={cfg.kind} className="size-3" muted />
                    </span>
                  </CommandItem>
                ))}
              </CommandGroup>
            )}
            {search.trim() && configs.length > 0 && (
              <CommandGroup heading={tr("backup.heading")}>
                {configs.map((cfg) => (
                  <CommandItem
                    key={`backup/${cfg.id}`}
                    value={tr("palette.backupSearch", { name: cfg.name, id: cfg.id })}
                    onSelect={() => {
                      close();
                      useTabs.getState().openBackup(cfg.id);
                    }}
                  >
                    <ArchiveRestore />
                    <span className="truncate">{tr("backup.tabTitle", { name: cfg.name })}</span>
                    <span className="ml-auto flex items-center gap-1 text-xs opacity-60">
                      <DbIcon kind={cfg.kind} className="size-3" muted />
                    </span>
                  </CommandItem>
                ))}
              </CommandGroup>
            )}
            {search.trim() && configs.some((c) => c.kind !== "sqlite") && (
              <CommandGroup heading={simple ? tr("novice.proHeading", { name: tr("sidebar.usersPrivileges") }) : tr("sidebar.usersPrivileges")}>
                {configs
                  .filter((cfg) => cfg.kind !== "sqlite")
                  .map((cfg) => (
                    <CommandItem
                      key={`users/${cfg.id}`}
                      value={tr("palette.usersRolesPrivilegesGrantsPermission", { name: cfg.name, id: cfg.id })}
                      onSelect={() => {
                        close();
                        useTabs.getState().openUsers(cfg.id);
                      }}
                    >
                      <ShieldCheck />
                      <span className="truncate">{tr("palette.usersPrivileges", { name: cfg.name })}</span>
                      <span className="ml-auto flex items-center gap-1 text-xs opacity-60">
                        <DbIcon kind={cfg.kind} className="size-3" muted />
                        {status[cfg.id]?.state === "connected" ? tr("sidebar.connected") : ""}
                      </span>
                    </CommandItem>
                  ))}
              </CommandGroup>
            )}
            {search.trim() && erTables.length > 0 && (
              <CommandGroup heading={simple ? tr("novice.proHeading", { name: tr("sidebar.erDiagram") }) : tr("sidebar.erDiagram")}>
                {erScopes.map(({ connId, database, schema }) => (
                  <CommandItem
                    key={`er/${connId}/${database}/${schema}`}
                    value={tr("palette.erErdDiagram", { schema: schema ?? "", database, name: byId[connId]?.name ?? "", connId })}
                    onSelect={() => {
                      close();
                      useTabs.getState().openEr(connId, database, schema);
                    }}
                  >
                    <Network />
                    <span className="truncate">{tr("palette.erDiagramList", { location: [database, schema].filter(Boolean).join(".") })}</span>
                    <span className="ml-auto truncate text-xs opacity-60">{byId[connId]?.name}</span>
                  </CommandItem>
                ))}
                {erTables.map(({ connId, table }) => (
                  <CommandItem
                    key={`er/${connId}/${table.database}/${table.schema}/${table.name}`}
                    value={tr("palette.erErdDiagramCenter", { name: table.name, schema: table.schema ?? "", database: table.database, name2: byId[connId]?.name ?? "", connId })}
                    onSelect={() => {
                      close();
                      useTabs.getState().openEr(connId, table.database, table.schema ?? null, table);
                    }}
                  >
                    <Network />
                    <span className="truncate">{tr("palette.erDiagramCenteredName", { name: table.name })}</span>
                    <span className="ml-auto truncate text-xs opacity-60">
                      {[byId[connId]?.name, table.database, table.schema].filter(Boolean).join(" / ")}
                    </span>
                  </CommandItem>
                ))}
              </CommandGroup>
            )}
            {search.trim() && tables.some((t) => t.kind === "table" && designable(t.connId)) && (
              <CommandGroup heading={simple ? tr("novice.proHeading", { name: tr("sidebar.designTable") }) : tr("sidebar.designTable")}>
                {tables
                  .filter((t) => t.kind === "table" && designable(t.connId))
                  .map(({ connId, table }) => {
                    const cfg = byId[connId];
                    const path = [cfg?.name, table.database, table.schema].filter(Boolean).join(" / ");
                    return (
                      <CommandItem
                        key={`design/${connId}/${table.database}/${table.schema}/${table.name}`}
                        value={tr("palette.design", { name: table.name, schema: table.schema ?? "", database: table.database, name2: cfg?.name ?? "", connId })}
                        onSelect={() => {
                          close();
                          useTabs.getState().openDesign(connId, table);
                        }}
                      >
                        <PencilRuler />
                        <span className="truncate">{tr("palette.designName", { name: table.name })}</span>
                        <span className="ml-auto flex min-w-0 items-center gap-1 truncate text-xs opacity-60">
                          {cfg && <DbIcon kind={cfg.kind} className="size-3" muted />}
                          {path}
                        </span>
                      </CommandItem>
                    );
                  })}
              </CommandGroup>
            )}
            {simple && searching && shownCommands.some((c) => c.pro) && (
              <CommandGroup heading={tr("novice.moreLink")}>
                {shownCommands
                  .filter((c) => c.pro)
                  .map((c) => (
                    <CommandItem
                      key={c.id}
                      value={`${c.label} ${c.keywords}`}
                      disabled={!!c.disabled}
                      onSelect={() => {
                        close();
                        runCommand(c.id);
                      }}
                    >
                      {c.icon}
                      {c.label}
                      <ProBadge />
                      {c.disabled && <span className="ml-auto text-xs">{c.disabled}</span>}
                      {SHORTCUT_LABELS[c.id] && <span className="ml-auto text-xs opacity-60">{SHORTCUT_LABELS[c.id]}</span>}
                    </CommandItem>
                  ))}
              </CommandGroup>
            )}
          </CommandList>
        </Command>
      </DialogContent>
    </Dialog>
  );
}
