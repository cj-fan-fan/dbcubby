import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { lazy, Suspense, useEffect, useMemo, useState } from "react";
import { Group, Panel, Separator } from "react-resizable-panels";

import { CommandPalette } from "@/components/CommandPalette";
import { HostKeyAlert, HostKeyHost } from "@/components/connection/HostKeyDialog";
import { TxChoiceHost } from "@/components/tabs/TxChoiceDialog";
import { PasswordPrompt } from "@/components/connection/PasswordPrompt";
import { StatusBar } from "@/components/layout/StatusBar";
import { TabBar } from "@/components/layout/TabBar";
import { Sidebar } from "@/components/sidebar/Sidebar";
import { EmptyState } from "@/components/tabs/EmptyState";
import { TransferHost } from "@/components/transfer/TransferHost";
import { ConfirmHost, PromptHost } from "@/components/ui/confirm";
import { useParamAsk } from "@/stores/paramAsk";
import { useBackupAsk, useDrift } from "@/stores/backupAsk";
import { renamedShown, useRenamed } from "@/stores/renamed";
import { useSchedule } from "@/stores/schedule";
import { useAgent } from "@/stores/agent";
import { useNotes } from "@/stores/notes";
import { useNovice } from "@/stores/novice";
import { useResultCompare } from "@/stores/resultCompare";
import { purgeKeptSecrets, scrubStoredPasswords } from "@/lib/keptLocally";
import { startOpenTabs } from "@/lib/openTabsStart";
import { rewriteStorage } from "@/lib/webStorage";
import { afterQuitQuestions } from "@/lib/quit";
import { updateShown } from "@/lib/update";
import { api } from "@/lib/api";
import { looksLikeConnectionString, projectApi } from "@/lib/project";
import { traceMark } from "@/lib/trace";
import { inCellEditor, isIdleTypingField } from "@/components/grid/fields";
import { SqlPreviewHost } from "@/components/tabs/SqlPreviewDialog";
import { UnsavedHost } from "@/components/tabs/UnsavedDialog";
import {
  type CommandId,
  EDITOR_COMMANDS,
  editGridFocused,
  hasModalRunHandler,
  isWindowCommand,
  inCodeEditor,
  runCommand,
  shortcutFor,
  TABLE_COMMANDS,
} from "@/lib/commands";
import { cn } from "@/lib/utils";
import { HintToast } from "@/components/novice/HintToast";
import { PlaceBanner } from "@/components/tabs/PlaceBanner";
import type { RedisFailover, TunnelEvent } from "@/lib/types";
import { WINDOWS } from "@/lib/platform";
import { useConnections } from "@/stores/connections";
import { queryHasEdits, showsDormant, type Tab, useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import { useUpdate } from "@/stores/update";
import { findPanelWidth, useFind } from "@/stores/find";
import { tr } from "@/i18n";

// Tab views load with the first tab of their kind: the SQL editor (CodeMirror) and the grids
// (Glide Data Grid) are most of the code, and the empty window at launch needs neither.
const QueryTabView = lazy(() => import("@/components/tabs/QueryTabView").then((m) => ({ default: m.QueryTabView })));
const TableTabView = lazy(() => import("@/components/tabs/TableTabView").then((m) => ({ default: m.TableTabView })));
const MongoQueryView = lazy(() => import("@/components/mongo/MongoQueryView").then((m) => ({ default: m.MongoQueryView })));
const CollectionView = lazy(() => import("@/components/mongo/CollectionView").then((m) => ({ default: m.CollectionView })));
const RedisKeyView = lazy(() => import("@/components/redis/RedisKeyView").then((m) => ({ default: m.RedisKeyView })));
const RedisConsoleView = lazy(() =>
  import("@/components/redis/RedisConsoleView").then((m) => ({ default: m.RedisConsoleView })),
);
// The table designer is loaded the first time one is opened.
const DesignTabView = lazy(() => import("@/components/design/DesignTabView"));
const DesignHosts = lazy(() => import("@/components/design/dialogs"));
const ParamsDialog = lazy(() => import("@/components/run/ParamsDialog"));
const ResultCompareDialog = lazy(() => import("@/components/compare/ResultCompareDialog"));
// ER diagrams (with their layout and export code): loaded the first time one is opened.
const ErTabView = lazy(() => import("@/components/er/ErTabView"));
const ServerStatusTabView = lazy(() => import("@/components/status/ServerStatusTabView"));
const UsersTabView = lazy(() => import("@/components/users/UsersTabView"));
const FailoverNotices = lazy(() => import("@/components/redis/FailoverNotices"));
const SchemaDiffTabView = lazy(() => import("@/components/schemaDiff/SchemaDiffTabView"));
const DataDiffTabView = lazy(() => import("@/components/dataDiff/DataDiffTabView"));
const SnapshotsTabView = lazy(() => import("@/components/schemaDiff/SnapshotsTabView"));
// Scheduled tasks: the panel (with its editor) and the missed-runs prompt load when needed.
const SchedulesTabView = lazy(() => import("@/components/schedule/SchedulesTabView"));
// AI agents: the activity panel and the approval window load when needed.
const AgentActivityTabView = lazy(() => import("@/components/agent/AgentActivityTabView"));
// 库的说明 (1.8.0): the overview page loads when first opened.
const NotesTabView = lazy(() => import("@/components/notes/NotesTabView"));
const ApprovalDialog = lazy(() => import("@/components/agent/ApprovalDialog"));
// Safety net (1.12.0): the Backup & Restore tab, the backup question and the outside-changes
// banner load the first time they are needed.
const BackupTabView = lazy(() => import("@/components/backup/BackupTabView"));
// 数据库体检 (1.13.0): loaded the first time a health check tab is opened.
const HealthTabView = lazy(() => import("@/components/health/HealthTabView"));
const QaTabView = lazy(() => import("@/components/qa/QaTabView"));
const BackupDecision = lazy(() => import("@/components/backup/BackupDecision"));
const DriftBanner = lazy(() => import("@/components/backup/DriftBanner"));
// 1.15.1: the new name; the old app still there or open.
const FolderBanner = WINDOWS ? lazy(() => import("@/components/layout/FolderBanner")) : null;
const SecretsBanner = WINDOWS ? lazy(() => import("@/components/layout/SecretsBanner")) : null;
const ReloadedBanner = lazy(() => import("@/components/layout/ReloadedBanner"));
const RenamedBanner = lazy(() => import("@/components/layout/RenamedBanner"));
const MissedDialog = lazy(() => import("@/components/schedule/MissedDialog"));
// Settings, the favorite and new-key dialogs load the first time they are opened, then stay
// mounted. History / favorites: loaded the first time the panel opens.
const LibraryPanel = lazy(() => import("@/components/library/LibraryPanel").then((m) => ({ default: m.LibraryPanel })));
const FindPanel = lazy(() => import("@/components/find/FindPanel"));
const SettingsDialog = lazy(() => import("@/components/settings/SettingsDialog").then((m) => ({ default: m.SettingsDialog })));
const FavoriteDialog = lazy(() => import("@/components/library/FavoriteDialog").then((m) => ({ default: m.FavoriteDialog })));
const ConnTransfer = lazy(() => import("@/components/connection/ConnTransfer"));
const SaveSnapshotDialog = lazy(() => import("@/components/schemaDiff/SaveSnapshotDialog"));
// The connection form (with its SSH / TLS pages and test report) is only needed once opened.
const ConnectionDialog = lazy(() => import("@/components/connection/ConnectionDialog").then((m) => ({ default: m.ConnectionDialog })));
// Project folders and connection failures explained (1.11.0): loaded when first needed.
const ProjectDialog = lazy(() => import("@/components/project/ProjectDialog"));
const DiagnosisDialog = lazy(() => import("@/components/project/DiagnosisDialog"));
// 新手界面 (1.15.0): 「更多功能」 and the glossary, loaded when first opened.
const MorePanel = lazy(() => import("@/components/novice/MorePanel"));
const GlossaryDialog = lazy(() => import("@/components/novice/GlossaryDialog"));
// Windows: 关于 DBCubby (1.17.0).
const AboutDialog = WINDOWS ? lazy(() => import("@/components/layout/AboutDialog")) : null;
// 报告问题 (1.17.0).
const ReportDialog = lazy(() => import("@/components/report/ReportDialog"));
// 开源组件 (2.0.0).
const LicensesDialog = lazy(() => import("@/components/layout/LicensesDialog"));
// 检查更新 (1.18.0).
const UpdateBanner = lazy(() => import("@/components/update/UpdateBanner"));
const UpdateDialog = lazy(() => import("@/components/update/UpdateDialog"));
const DormantView = lazy(() => import("@/components/tabs/RestoredTab").then((m) => ({ default: m.DormantView })));
const RestoredBanner = lazy(() => import("@/components/tabs/RestoredTab").then((m) => ({ default: m.RestoredBanner })));
const NewKeyDialog = lazy(() => import("@/components/redis/NewKeyDialog").then((m) => ({ default: m.NewKeyDialog })));

/** Mounts `children` (a lazy dialog) once `open` has been true. */
function OnceOpened({ open, children }: { open: boolean; children: React.ReactNode }) {
  const [wanted, setWanted] = useState(open);
  useEffect(() => {
    if (open) setWanted(true);
  }, [open]);
  return wanted || open ? <Suspense fallback={null}>{children}</Suspense> : null;
}

function LazyDialogs() {
  const settings = useUi((s) => s.settings !== null);
  const favorite = useUi((s) => s.favoriteDraft !== null);
  const newKey = useUi((s) => s.newKey !== null);
  const connTransfer = useUi((s) => s.connExport !== null || s.connImport !== null);
  const snapshotSave = useUi((s) => s.snapshotSave !== null);
  const connection = useUi((s) => s.connectionDialog !== null);
  const project = useUi((s) => s.project !== null);
  const diagnosis = useUi((s) => s.diagnosis !== null);
  const more = useNovice((s) => s.moreOpen);
  const glossary = useNovice((s) => s.glossaryOpen !== null);
  const about = useUi((s) => s.aboutOpen);
  const report = useUi((s) => s.reportOpen);
  const licenses = useUi((s) => s.licensesOpen);
  const update = useUpdate((s) => s.open);
  return (
    <>
      <OnceOpened open={report}>
        <ReportDialog />
      </OnceOpened>
      <OnceOpened open={licenses}>
        <LicensesDialog />
      </OnceOpened>
      <OnceOpened open={update}>
        <UpdateDialog />
      </OnceOpened>
      {AboutDialog && (
        <OnceOpened open={about}>
          <AboutDialog />
        </OnceOpened>
      )}
      <OnceOpened open={more}>
        <MorePanel />
      </OnceOpened>
      <OnceOpened open={glossary}>
        <GlossaryDialog />
      </OnceOpened>
      <OnceOpened open={project}>
        <ProjectDialog />
      </OnceOpened>
      <OnceOpened open={diagnosis}>
        <DiagnosisDialog />
      </OnceOpened>
      <OnceOpened open={connection}>
        <ConnectionDialog />
      </OnceOpened>
      <OnceOpened open={snapshotSave}>
        <SaveSnapshotDialog />
      </OnceOpened>
      <OnceOpened open={settings}>
        <SettingsDialog />
      </OnceOpened>
      <OnceOpened open={favorite}>
        <FavoriteDialog />
      </OnceOpened>
      <OnceOpened open={newKey}>
        <NewKeyDialog />
      </OnceOpened>
      <OnceOpened open={connTransfer}>
        <ConnTransfer />
      </OnceOpened>
    </>
  );
}

function dialogOpen() {
  return document.querySelector('[role="dialog"]') !== null;
}

function dispatch(id: CommandId) {
  if (dialogOpen() && !isWindowCommand(id)) {
    // Inside a modal only the palette toggle and the modal's own ⌘↵ action make sense.
    if (id === "command_palette" && useUi.getState().paletteOpen) runCommand(id);
    else if (id === "run" && hasModalRunHandler()) runCommand(id);
    return;
  }
  runCommand(id);
}

/** Text fields keep their own editing keys (⌘Z, ⌘⌫…); the grid's empty typing field is the grid. */
function isTextField(t: EventTarget | null): boolean {
  if (isIdleTypingField(t)) return false;
  return t instanceof HTMLElement && (t.isContentEditable || !!t.closest("input, textarea, select"));
}

/**
 * Whether a table shortcut should run now. Outside table tabs the keys are left alone
 * (⌘D in the SQL editor selects the next match). In text fields and cell editors the
 * field's own meaning wins; keys without one there are swallowed so the native menu does
 * not act on the grid behind.
 */
function tableShortcut(id: CommandId, e: KeyboardEvent): boolean {
  const tabs = useTabs.getState();
  const kind = tabs.tabs.find((t) => t.id === tabs.activeId)?.kind;
  if (kind === "design") return designShortcut(id, e);
  // ER diagrams: ⌘R reloads; the other table keys mean nothing there.
  if (kind === "er" || kind === "status" || kind === "users") return id === "refresh";
  if (kind === "schemaDiff" || kind === "dataDiff" || kind === "snapshots") return false;
  if (kind === "schedules" || kind === "agentActivity" || kind === "notes" || kind === "backup" || kind === "health") return id === "refresh";
  if (kind === "qa") return false;
  // Redis values: ⌘S from the value's text area too (it has no meaning of its own there).
  if (kind === "redisKey") return id === "save_edits";
  if (kind === "query" || kind === "mongo") {
    // The editor keeps its keys; ⌘S / ⌥⌘P save or preview result edits from anywhere.
    // ⌘I outside the grid asks the AI (1.9.0) instead of CodeMirror's "select parent syntax".
    if (id === "add_row" && !editGridFocused(e.target)) return true;
    if (!editGridFocused(e.target)) {
      const tab = tabs.tabs.find((t) => t.id === tabs.activeId);
      const pending = tab?.kind === "query" ? queryHasEdits(tab) : tab?.kind === "mongo" && tab.unsaved > 0;
      return (id === "save_edits" || id === "preview_edits") && pending;
    }
  } else if (kind === "collection") {
    // Outside the grid (filter fields, JSON view): only save / preview / refresh.
    if (!editGridFocused(e.target) && !isTextField(e.target)) {
      return id === "save_edits" || id === "preview_edits" || id === "refresh" || id === "undo_edit" || id === "redo_edit";
    }
  } else if (kind !== "table") return false;
  const editor = inCellEditor(e.target);
  if (!editor && !isTextField(e.target)) return true;
  const native = id === "delete_rows" || id === "undo_edit" || id === "redo_edit";
  // Save / preview / refresh work from the filter field; a cell editor saves by itself.
  if (!editor && (id === "save_edits" || id === "preview_edits" || id === "refresh")) return true;
  if (!native && !(editor && id === "save_edits")) e.preventDefault();
  return false;
}

/**
 * The designer's fields all edit its draft, so ⌘Z / ⇧⌘Z undo the draft even while typing.
 * ⌘⌫ keeps its text meaning in fields; NULL / DEFAULT mean nothing here.
 */
function designShortcut(id: CommandId, e: KeyboardEvent): boolean {
  if (id === "set_null" || id === "set_default") {
    e.preventDefault();
    return false;
  }
  return !(id === "delete_rows" && isTextField(e.target));
}

/** Views that keep what they read themselves start over when the tab reads from another place. */
function startsOver(t: Tab): string | undefined {
  return t.kind === "collection" || t.kind === "redisKey" || t.kind === "er" ? t.from?.key : undefined;
}

function TabView({ tab: t, active }: { tab: Tab; active: boolean }) {
  switch (t.kind) {
    case "query":
      return <QueryTabView tab={t} active={active} />;
    case "table":
      return <TableTabView tab={t} />;
    case "mongo":
      return <MongoQueryView tab={t} active={active} />;
    case "collection":
      return <CollectionView tab={t} />;
    case "redisKey":
      // A key whose name wasn't kept is never read as the key "" (showsDormant shows this anyway).
      return t.keyNotKept ? <DormantView tab={t} /> : <RedisKeyView tab={t} />;
    case "design":
      return <DesignTabView tab={t} active={active} />;
    case "er":
      return <ErTabView tab={t} active={active} />;
    case "schemaDiff":
      return <SchemaDiffTabView tab={t} active={active} />;
    case "dataDiff":
      return <DataDiffTabView tab={t} active={active} />;
    case "status":
      return <ServerStatusTabView tab={t} active={active} />;
    case "users":
      return <UsersTabView tab={t} active={active} />;
    case "snapshots":
      return <SnapshotsTabView tab={t} active={active} />;
    case "schedules":
      return <SchedulesTabView tab={t} active={active} />;
    case "agentActivity":
      return <AgentActivityTabView tab={t} active={active} />;
    case "notes":
      return <NotesTabView tab={t} active={active} />;
    case "backup":
      return <BackupTabView tab={t} active={active} />;
    case "health":
      return <HealthTabView tab={t} active={active} />;
    case "qa":
      return <QaTabView tab={t} active={active} />;
    default:
      return <RedisConsoleView tab={t} active={active} />;
  }
}

export default function App() {
  const tabs = useTabs((s) => s.tabs);
  const activeId = useTabs((s) => s.activeId);
  const collapsed = useUi((s) => s.sidebarCollapsed);
  const library = useUi((s) => s.library);
  const finding = useFind((s) => s.target !== null);
  // As wide as fits the window when it opens; dragging it later is the user's.
  const findWidth = useMemo(() => findPanelWidth(window.innerWidth), [finding]);
  const appName = useConnections((s) => s.appInfo?.name);
  const failoverShown = useUi((s) => s.failovers.length > 0);
  // The placeholder panel loads the first time a statement has placeholders.
  const paramsAsked = useParamAsk((s) => s.current !== null);
  const comparing = useResultCompare((s) => s.from !== null);
  const missedShown = useSchedule((s) => s.missed.length > 0);
  const approving = useAgent((s) => s.approvals.length > 0);
  const backupAsked = useBackupAsk((s) => s.current !== null);
  const driftShown = useDrift((s) => Object.keys(s.reports).length > 0 || !!s.intro?.length || s.introDone !== null);

  const renamed = useRenamed((s) => renamedShown(s.view));
  const updateToShow = useUpdate((s) => updateShown(s.view));

  // 1.15.0: a closed tab's 「编辑」 state goes with it.
  useEffect(
    () =>
      useTabs.subscribe((t, prev) => {
        if (t.tabs === prev.tabs) return;
        const n = useNovice.getState();
        const open = new Set(t.tabs.map((x) => x.id));
        for (const id of Object.keys(n.editing)) if (!open.has(id)) n.setEditing(id, false);
      }),
    [],
  );

  // 1.17.0: passwords that earlier versions kept in this window's storage (the Redis console's
  // history, placeholder values) or on disk are removed, after start and out of its way.
  useEffect(() => {
    const t = window.setTimeout(() => {
      void purgeKeptSecrets()
        .then((removed) => rewriteStorage(removed > 0))
        .catch(() => {});
      // And what they kept on disk (query history, backup records, logs…).
      void scrubStoredPasswords();
    }, 5000);
    return () => window.clearTimeout(t);
  }, []);

  // 1.12.0: the one-time question about snapshots for older connections, well after start.
  useEffect(() => {
    const t = window.setTimeout(() => void import("@/lib/backupIntro").then((m) => m.checkIntro(useConnections.getState().configs.map((c) => c.id))).catch(() => {}), 4000);
    return () => window.clearTimeout(t);
  }, []);

  useEffect(() => {
    traceMark("first render committed");
    // The window starts hidden (tauri.conf.json) and is shown once the first render is in the
    // DOM; its background already has the theme's color (lib.rs), so nothing flashes white.
    // Not from requestAnimationFrame: WebKit does not run frames for a hidden window, so that
    // waited for the 3-second fallback in lib.rs.
    traceMark("show requested");
    const win = getCurrentWindow();
    // Started in the background by an AI agent (`db-client --mcp`): no window, no focus; the
    // Dock icon or an approval brings it up.
    void api
      .appInfo()
      .then((i) => !i.startHidden, () => true)
      .then((show) => {
        if (!show) return traceMark("started hidden for an agent");
        return win
          .show()
          .then(() => traceMark("shown"))
          .then(() => win.setFocus());
      })
      .catch(() => {});
    void useConnections
      .getState()
      .init()
      .then(() => traceMark("connections listed"))
      // 1.17.0: the last run's tabs, once the connections are known; nothing is connected.
      .then(() => startOpenTabs());
    useSchedule.getState().init();
    useAgent.getState().init();
    useNotes.getState().init();
    useRenamed.getState().init();
    useUpdate.getState().init();
    // SSH tunnel up / reconnecting / down, for the sidebar and status bar.
    const unlisten = listen<TunnelEvent>("tunnel", (e) => {
      useConnections.getState().onTunnelEvent(e.payload);
      // The tunnel dropped: transactions on connections through it are gone.
      useTabs.getState().onTunnel(e.payload);
    });
    // A Redis sentinel moved the master: the connection already switched; say so and reload.
    const unlistenFailover = listen<RedisFailover>("redis://failover", (e) => {
      useUi.getState().addFailover(e.payload);
      const c = useConnections.getState();
      if (c.status[e.payload.connId]?.state === "connected") void c.refresh(e.payload.connId);
    });
    // ⌘Q, closing the window or the Dock / logout while a table has unsaved changes or a
    // transaction is open: save / discard and commit / roll back first.
    const unlistenQuit = listen("quit-requested", async () => {
      // The window may be hidden (scheduled tasks keep the app open): questions need it.
      await getCurrentWindow().show().catch(() => {});
      await afterQuitQuestions(tr("common.quitting"), () => api.quitApp());
    });
    return () => {
      void unlisten.then((f) => f());
      void unlistenQuit.then((f) => f());
      void unlistenFailover.then((f) => f());
    };
  }, []);

  useEffect(() => {
    if (appName) document.title = appName;
  }, [appName]);

  // 1.11.0: a project folder dropped on the window opens it; a connection string pasted on
  // the empty page or the sidebar opens a filled-in new connection. The paste event's own
  // text is used: the clipboard is never read.
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let live = true;
    // Loaded after start-up: the webview module isn't needed for the first paint.
    void import("@tauri-apps/api/webview")
      .then(({ getCurrentWebview }) =>
        getCurrentWebview().onDragDropEvent((e) => {
          if (e.payload.type !== "drop" || e.payload.paths.length !== 1 || dialogOpen()) return;
          useUi.getState().openProject(e.payload.paths[0]);
        }),
      )
      .then((f) => (live ? (unlisten = f) : f()));
    // Where a pasted connection string is taken: the empty page and the sidebar, nothing editable.
    const pasteTarget = (target: EventTarget | null) => {
      if (dialogOpen()) return false;
      const t = target instanceof HTMLElement ? target : null;
      if (t?.closest("input, textarea, [contenteditable], .cm-editor")) return false;
      return !t || t === document.body || !!t.closest("[data-paste-connection]");
    };
    // WebKit keeps Edit › Paste (and ⌘V) disabled when nothing editable has focus, unless the
    // page cancels `beforepaste`; then the paste event below is delivered.
    const onBeforePaste = (e: Event) => {
      if (pasteTarget(e.target)) e.preventDefault();
    };
    const onPaste = (e: ClipboardEvent) => {
      if (!pasteTarget(e.target)) return;
      const text = e.clipboardData?.getData("text/plain") ?? "";
      if (!looksLikeConnectionString(text)) return;
      e.preventDefault();
      void projectApi.parse(text).then((r) => {
        if (r.config) useUi.getState().openPrefilledConnection({ config: r.config, password: r.password, source: "paste" });
      });
    };
    document.addEventListener("beforepaste", onBeforePaste);
    document.addEventListener("paste", onPaste);
    return () => {
      live = false;
      unlisten?.();
      document.removeEventListener("beforepaste", onBeforePaste);
      document.removeEventListener("paste", onPaste);
    };
  }, []);

  // Shortcuts arrive from the native menu and/or as key events; runCommand de-duplicates.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const id = shortcutFor(e);
      if (!id) return;
      if (TABLE_COMMANDS.has(id) && !tableShortcut(id, e)) return;
      if (EDITOR_COMMANDS.has(id) && !inCodeEditor(e.target)) return;
      // Keys inside a modal belong to it: its editor handles ⌘↵ itself.
      if (id === "run" && dialogOpen()) return;
      e.preventDefault();
      e.stopPropagation();
      dispatch(id);
    };
    window.addEventListener("keydown", onKey, true);
    const unlisten = listen<string>("menu", (e) => dispatch(e.payload as CommandId));
    return () => {
      window.removeEventListener("keydown", onKey, true);
      void unlisten.then((f) => f());
    };
  }, []);

  return (
    <div className="flex h-full flex-col">
      <Group orientation="horizontal" className="min-h-0 flex-1">
        {!collapsed && (
          <>
            <Panel id="sidebar" defaultSize={264} minSize={190} maxSize={520}>
              <Sidebar />
            </Panel>
            <Separator className="resize-handle" />
          </>
        )}
        <Panel id="main" minSize={400}>
          <div className={cn("flex h-full min-w-0 flex-col", collapsed && !WINDOWS && "[&>div:first-child]:pl-[78px]")}>
            <TabBar />
            {FolderBanner && (
              <Suspense fallback={null}>
                <FolderBanner />
              </Suspense>
            )}
            {SecretsBanner && (
              <Suspense fallback={null}>
                <SecretsBanner />
              </Suspense>
            )}
            <Suspense fallback={null}>
              <ReloadedBanner />
            </Suspense>
            {updateToShow && (
              <Suspense fallback={null}>
                <UpdateBanner />
              </Suspense>
            )}
            {renamed && (
              <Suspense fallback={null}>
                <RenamedBanner />
              </Suspense>
            )}
            {driftShown && (
              <Suspense fallback={null}>
                <DriftBanner />
              </Suspense>
            )}
            <main className="relative min-h-0 flex-1">
              <HostKeyAlert />
              {tabs.length === 0 && <EmptyState />}
              {tabs.map((t) => (
                <div key={t.id} className={cn("absolute inset-0", t.id !== activeId && "invisible")}>
                  <div className="flex h-full flex-col">
                    <PlaceBanner tab={t} />
                    {t.restored && (
                      <Suspense fallback={null}>
                        <RestoredBanner tab={t} />
                      </Suspense>
                    )}
                    <div className="relative min-h-0 flex-1">
                      <Suspense fallback={null}>
                        {showsDormant(t) ? (
                          <DormantView tab={t} />
                        ) : (
                          <TabView key={startsOver(t)} tab={t} active={t.id === activeId} />
                        )}
                      </Suspense>
                    </div>
                  </div>
                </div>
              ))}
            </main>
          </div>
        </Panel>
        {finding && (
          <>
            <Separator className="resize-handle" />
            <Panel id="find" defaultSize={findWidth} minSize={260} maxSize={600}>
              <Suspense fallback={null}>
                <FindPanel />
              </Suspense>
            </Panel>
          </>
        )}
        {library && (
          <>
            <Separator className="resize-handle" />
            <Panel id="library" defaultSize={300} minSize={240} maxSize={560}>
              <Suspense fallback={null}>
                <LibraryPanel />
              </Suspense>
            </Panel>
          </>
        )}
      </Group>
      <StatusBar />
      <PasswordPrompt />
      <CommandPalette />
      <ConfirmHost />
      <HostKeyHost />
      <PromptHost />
      <TxChoiceHost />
      <UnsavedHost />
      <SqlPreviewHost />
      <LazyDialogs />
      <TransferHost />
      <HintToast />
      {failoverShown && (
        <Suspense fallback={null}>
          <FailoverNotices />
        </Suspense>
      )}
      {paramsAsked && (
        <Suspense fallback={null}>
          <ParamsDialog />
        </Suspense>
      )}
      {approving && (
        <Suspense fallback={null}>
          <ApprovalDialog />
        </Suspense>
      )}
      {backupAsked && (
        <Suspense fallback={null}>
          <BackupDecision />
        </Suspense>
      )}
      {missedShown && (
        <Suspense fallback={null}>
          <MissedDialog />
        </Suspense>
      )}
      {comparing && (
        <Suspense fallback={null}>
          <ResultCompareDialog />
        </Suspense>
      )}
      {tabs.some((t) => t.kind === "design" || t.kind === "er") && (
        <Suspense fallback={null}>
          <DesignHosts />
        </Suspense>
      )}
    </div>
  );
}
