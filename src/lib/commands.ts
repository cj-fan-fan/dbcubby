// App-level commands, shared by the native menu, keyboard shortcuts and the command palette.
import { invoke } from "@/lib/invoke";
import { open as openFileDialog } from "@tauri-apps/plugin-dialog";

import type { TableGridActions } from "@/components/grid/EditGrid";
import { CONN_FILE_FILTERS } from "@/lib/connfile";
import { isDesignable } from "@/lib/designable";
import { keys, windowsKeysOf } from "@/lib/keys";
import { WINDOWS } from "@/lib/platform";
import { allLoadedTables, useConnections } from "@/stores/connections";
import { hasTx, txOpen, unsavedCount, useTabs } from "@/stores/tabs";
import { runDatagenCommand, runTransferCommand, selectedPlace, tabPlace, type TransferCommand } from "@/stores/transfers";
import { type FindTarget, useFind } from "@/stores/find";
import { useNovice } from "@/stores/novice";
import { useUi } from "@/stores/ui";
import { useUpdate } from "@/stores/update";
import { tr } from "@/i18n";

/** What an editor-like tab can do (registered by its view while mounted). */
export interface TabActions {
  /** ⌘↵: the statement at the cursor or the selection. */
  run?: () => void;
  /** ⇧⌘↵: every statement. */
  runAll?: () => void;
  /** Puts text into the editor / input line (history, favorites). */
  insert?: (text: string) => void;
  /** The selection, else the statement at the cursor. */
  currentText?: () => string;
  /** Table tabs: row and cell commands on the grid's selection. */
  table?: TableGridActions;
  /** ⇧⌘E: export what the tab shows (table with its filter, result, collection…). */
  exportData?: () => void;
  /** Reload what the tab shows (after an import into it). */
  refresh?: () => void;
  /** Table designer: the 数据 menu's commands (save, preview, undo, add, delete…). */
  design?: (id: CommandId) => void;
  /** ⌘E / ⌃⌘E: execution plan of the statement at the cursor (estimate / run and measure). */
  explain?: (mode: "estimate" | "analyze") => void;
  /** ⌥⌘L: format the SQL (the selection, else everything). */
  format?: () => void;
  /** AI helpers (1.9.0): ⌘I 写查询, 解释, 为什么慢. */
  ai?: (task: "generate" | "explain" | "slow") => void;
  /** 核对 (1.9.0): rule checks of the editor's SQL. */
  check?: () => void;
}

const actions = new Map<string, TabActions>();
/** Text waiting for a tab whose view has not mounted yet (opened from history). */
const queuedInserts = new Map<string, { text: string; run: boolean }>();

export function registerTabActions(tabId: string, a: TabActions) {
  actions.set(tabId, a);
  const queued = queuedInserts.get(tabId);
  if (queued && a.insert) {
    queuedInserts.delete(tabId);
    requestAnimationFrame(() => deliver(tabId, queued.text, queued.run));
  }
  return () => {
    if (actions.get(tabId) === a) actions.delete(tabId);
  };
}

/** 表格 / 图表 of the shown result (⌥⌘C), registered by the result views. */
const chartToggles = new Map<string, () => void>();

export function registerChartToggle(tabId: string, fn: () => void) {
  chartToggles.set(tabId, fn);
  return () => {
    if (chartToggles.get(tabId) === fn) chartToggles.delete(tabId);
  };
}

/** Grid commands registered on their own (a grid inside a view that registers the rest). */
const gridActions = new Map<string, TableGridActions>();

export function registerGridActions(tabId: string, a: TableGridActions) {
  gridActions.set(tabId, a);
  return () => {
    if (gridActions.get(tabId) === a) gridActions.delete(tabId);
  };
}

/** ⌘S of views that save one value themselves (the Redis value editors), by tab. */
const saveActions = new Map<string, () => void>();

export function registerTabSave(tabId: string, fn: () => void) {
  saveActions.set(tabId, fn);
  return () => {
    if (saveActions.get(tabId) === fn) saveActions.delete(tabId);
  };
}

/** The tab's own ⌘S: whether there was one to run. */
export function runTabSave(tabId: string | null): boolean {
  const fn = saveActions.get(tabId ?? "");
  fn?.();
  return !!fn;
}

export function tabActions(tabId: string | null): TabActions | undefined {
  if (!tabId) return undefined;
  const grid = gridActions.get(tabId);
  const a = actions.get(tabId);
  return grid ? { ...a, table: grid } : a;
}

function deliver(tabId: string, text: string, run: boolean) {
  actions.get(tabId)?.insert?.(text);
  // The inserted text is selected; running runs the selection. Views re-register their
  // handlers after the insert renders, so look them up again a moment later.
  if (run) window.setTimeout(() => actions.get(tabId)?.run?.(), 60);
}

/** Inserts into the tab now, or once its view is up; with `run`, runs it afterwards. */
export function insertIntoTab(tabId: string, text: string, { run = false }: { run?: boolean } = {}) {
  useTabs.getState().setActive(tabId);
  if (actions.get(tabId)?.insert) deliver(tabId, text, run);
  else queuedInserts.set(tabId, { text, run });
}

let modalRun: (() => void) | null = null;

/** A modal with its own ⌘↵ action (the document editor saves). Wins over the tab's handler while open. */
export function registerModalRunHandler(fn: () => void) {
  modalRun = fn;
  return () => {
    if (modalRun === fn) modalRun = null;
  };
}

export const hasModalRunHandler = () => modalRun !== null;

export type CommandId =
  | "new_connection"
  | "new_query"
  | "new_table"
  | "design_table"
  | "er_diagram"
  | "schema_diff"
  | "data_diff"
  | "save_schema_snapshot"
  | "schema_snapshots"
  | "server_status"
  | "users"
  | "schedules"
  | "agent_activity"
  | "db_notes"
  | "health_check"
  | "find_in_database"
  | "qa"
  | "ai_ask"
  | "ai_explain"
  | "ai_slow"
  | "sql_check"
  | "close_tab"
  | "run"
  | "run_all"
  | "explain"
  | "explain_analyze"
  | "format_sql"
  | "tx_commit"
  | "tx_rollback"
  | "toggle_commit_mode"
  | "command_palette"
  | "toggle_sidebar"
  | "history"
  | "favorites"
  | "save_favorite"
  | "settings"
  // Import / export (文件 menu).
  | "export"
  | "import_data"
  | "run_sql_file"
  | "dump_database"
  | "generate_data"
  | "export_connections"
  | "import_connections"
  | "open_project"
  // Table editing (数据 menu).
  | "save_edits"
  | "preview_edits"
  | "discard_edits"
  | "refresh"
  | "add_row"
  | "duplicate_row"
  | "delete_rows"
  | "set_null"
  | "set_default"
  | "undo_edit"
  | "redo_edit"
  | "follow_link"
  | "toggle_chart"
  // 新手界面 (1.15.0): the mode, the glossary, 备份和恢复 in the 工具 menu, the 更多功能 panel.
  | "toggle_simple_mode"
  | "glossary"
  | "backup_restore"
  | "more_features"
  // The window (1.17.0): on Windows their keys come from the web view, see `MENU_KEYS`.
  | "quit"
  | "close_window"
  | "fullscreen"
  // Windows: 关于 DBCubby, a dialog of the web view (1.17.0).
  | "about"
  // 报告问题 (1.17.0): 帮助 menu on macOS, ☰ on Windows, ⌘K.
  | "report_problem"
  | "check_updates"
  // 开源组件 (2.0.0): 帮助 menu on macOS, the button in 关于 on Windows.
  | "open_source_licenses"
  // Multiple cursors in the SQL / Mongo editor (编辑 menu).
  | EditorCommand;

export type EditorCommand = "add_cursor_above" | "add_cursor_below" | "select_next_occurrence" | "select_all_occurrences";

/** Editor commands: they act on the focused code editor only. */
export const EDITOR_COMMANDS: ReadonlySet<CommandId> = new Set<EditorCommand>([
  "add_cursor_above",
  "add_cursor_below",
  "select_next_occurrence",
  "select_all_occurrences",
]);

const editors = new Map<Element, (id: EditorCommand) => void>();

/** A code editor (its `.cm-editor` element) takes the editor commands while it has the focus. */
export function registerEditor(dom: Element, run: (id: EditorCommand) => void): () => void {
  editors.set(dom, run);
  return () => {
    editors.delete(dom);
  };
}

/** The focused code editor's command runner. */
function focusedEditor(): ((id: EditorCommand) => void) | undefined {
  const el = document.activeElement?.closest(".cm-editor");
  return el ? editors.get(el) : undefined;
}

/** The key went to a code editor (editor commands are left alone elsewhere). */
export function inCodeEditor(target: EventTarget | null): boolean {
  return target instanceof Element && !!target.closest(".cm-editor");
}

/** Shortcuts that only mean something in a table tab. */
export const TABLE_COMMANDS: ReadonlySet<CommandId> = new Set([
  "save_edits",
  "preview_edits",
  "discard_edits",
  "refresh",
  "add_row",
  "duplicate_row",
  "delete_rows",
  "set_null",
  "set_default",
  "undo_edit",
  "redo_edit",
  "follow_link",
]);

/** 导入连接…: pick a .dbconn file, then the import dialog reads it. */
async function chooseConnFile() {
  const path = await openFileDialog({ title: tr("conn.importConnections"), multiple: false, directory: false, filters: CONN_FILE_FILTERS });
  if (typeof path === "string") useUi.getState().openConnImport(path);
}

/** 打开项目文件夹… (1.11.0): the app's own open panel, folders only. */
export async function chooseProjectFolder() {
  const path = await openFileDialog({ title: tr("project.openProjectFolder"), multiple: false, directory: true });
  if (typeof path === "string") useUi.getState().openProject(path);
}

/** Shortcut labels (mirrors src-tauri/src/menu.rs), for buttons, the palette and the help list. */
const MAC_SHORTCUTS: Partial<Record<CommandId, string>> = {
  new_query: "⌘T",
  new_connection: "⌘N",
  new_table: "⇧⌘N",
  design_table: "⌥⌘T",
  er_diagram: "⌥⌘R",
  schema_diff: "⇧⌘M",
  data_diff: "⌥⇧⌘M",
  server_status: "⌥⌘A",
  users: "⌥⌘U",
  schedules: "⌥⌘J",
  agent_activity: "⌥⌘K",
  db_notes: "⌥⌘I",
  ai_ask: "⌘I",
  close_tab: "⌘W",
  run: "⌘↵",
  run_all: "⇧⌘↵",
  explain: "⌘E",
  explain_analyze: "⌃⌘E",
  format_sql: "⌥⌘L",
  tx_commit: "⌃⌘C",
  tx_rollback: "⌃⌘R",
  command_palette: "⌘K",
  toggle_sidebar: "⌥⌘S",
  history: "⌘Y",
  favorites: "⌥⌘B",
  save_favorite: "⇧⌘D",
  settings: "⌘,",
  export: "⇧⌘E",
  import_data: "⇧⌘I",
  run_sql_file: "⇧⌘O",
  save_edits: "⌘S",
  preview_edits: "⌥⌘P",
  refresh: "⌘R",
  add_row: "⌘I",
  duplicate_row: "⌘D",
  delete_rows: "⌘⌫",
  set_null: "⌥⌘N",
  set_default: "⌥⌘E",
  undo_edit: "⌘Z",
  redo_edit: "⇧⌘Z",
  follow_link: "⌘J",
  toggle_chart: "⌥⌘C",
  toggle_simple_mode: "⌥⌘0",
  add_cursor_above: "⌥⌘↑",
  add_cursor_below: "⌥⌘↓",
  select_next_occurrence: "⌃G",
  select_all_occurrences: "⇧⌘L",
  quit: "⌘Q",
  close_window: "⇧⌘W",
};

/** The same, as this system writes them. */
export const SHORTCUT_LABELS = Object.fromEntries(
  Object.entries(MAC_SHORTCUTS).map(([id, k]) => [id, keys(k)]),
) as Partial<Record<CommandId, string>>;

/** Windows: what each combination runs. ⌘I is "add row" here; the query tabs ask the AI with it. */
const WINDOWS_COMMANDS = new Map<string, CommandId>(
  (Object.entries(SHORTCUT_LABELS) as [CommandId, string][]).filter(([id]) => id !== "ai_ask").map(([id, k]) => [k, id]),
);
// Habits of Windows, on top of the labels.
WINDOWS_COMMANDS.set("Ctrl+Backspace", "delete_rows");
WINDOWS_COMMANDS.set("Ctrl+Y", "redo_edit");

/**
 * Windows (1.17.0): menu items the backend does itself. macOS's menu bar has their keys; the
 * ☰ menu only shows them, so the web view sends them to the code the menu item runs (quit asks
 * about unsaved edits and open transactions first, as ☰ › 退出 does).
 */
const MENU_KEYS: ReadonlySet<CommandId> = new Set(["quit", "close_window", "fullscreen"]);

/** Quit, close the window, full screen: they work with a dialog open too, as on macOS. */
export const isWindowCommand = (id: CommandId) => MENU_KEYS.has(id);

/** What Windows' keys run, for the shortcut check in commands.test.ts. */
export function windowsCommandOf(keysText: string): CommandId | null {
  return keysText === "F11" ? "fullscreen" : (WINDOWS_COMMANDS.get(keysText) ?? null);
}

const lastFired = new Map<CommandId, number>();

/**
 * Runs a command. The native menu and the web view can both see the same shortcut;
 * repeats within 150 ms are ignored so an action never fires twice.
 */
export function runCommand(id: CommandId) {
  const now = performance.now();
  if (now - (lastFired.get(id) ?? -1e9) < 150) return;
  lastFired.set(id, now);

  const ui = useUi.getState();
  const tabs = useTabs.getState();
  const active = tabs.tabs.find((t) => t.id === tabs.activeId);
  if (MENU_KEYS.has(id)) {
    void invoke("menu_key", { id }).catch(() => {});
    return;
  }
  switch (id) {
    case "about":
      ui.setAboutOpen(true);
      break;
    case "report_problem":
      ui.setReportOpen(true);
      break;
    case "open_source_licenses":
      ui.setLicensesOpen(true);
      break;
    case "check_updates":
      void useUpdate.getState().check();
      break;
    case "new_connection":
      ui.openNewConnection();
      break;
    case "new_query":
      tabs.newQuery();
      break;
    case "new_table":
    case "design_table":
      openDesigner(id === "new_table");
      break;
    case "er_diagram":
      openErDiagram();
      break;
    case "schema_diff":
      openSchemaDiff();
      break;
    case "data_diff":
      openDataDiff();
      break;
    case "save_schema_snapshot":
      openSaveSnapshot();
      break;
    case "schema_snapshots":
      tabs.openSnapshots();
      break;
    case "server_status":
      openServerStatus();
      break;
    case "users":
      openUsers();
      break;
    case "schedules":
      tabs.openSchedules();
      break;
    case "agent_activity":
      tabs.openAgentActivity();
      break;
    case "db_notes":
      openDbNotes();
      break;
    case "health_check":
      openHealthCheck();
      break;
    case "find_in_database":
      openFindInDatabase();
      break;
    case "qa":
      openQa();
      break;
    case "toggle_simple_mode": {
      const n = useNovice.getState();
      const mode = n.mode === "simple" ? "full" : "simple";
      void n.setMode(mode);
      keepEditsOnSwitch(mode);
      break;
    }
    case "glossary":
      useNovice.getState().openGlossary(null);
      break;
    case "more_features":
      useNovice.getState().setMoreOpen(true);
      break;
    case "backup_restore":
      openBackupRestore();
      break;
    case "close_tab":
      if (tabs.activeId) void tabs.closeTab(tabs.activeId);
      break;
    case "run":
      if (modalRun) modalRun();
      else tabActions(tabs.activeId)?.run?.();
      break;
    case "run_all":
      tabActions(tabs.activeId)?.runAll?.();
      break;
    case "explain":
    case "explain_analyze":
      tabActions(tabs.activeId)?.explain?.(id === "explain" ? "estimate" : "analyze");
      break;
    case "format_sql":
      tabActions(tabs.activeId)?.format?.();
      break;
    case "ai_ask":
      tabActions(tabs.activeId)?.ai?.("generate");
      break;
    case "ai_explain":
      tabActions(tabs.activeId)?.ai?.("explain");
      break;
    case "ai_slow":
      tabActions(tabs.activeId)?.ai?.("slow");
      break;
    case "sql_check":
      tabActions(tabs.activeId)?.check?.();
      break;
    case "add_cursor_above":
    case "add_cursor_below":
    case "select_next_occurrence":
    case "select_all_occurrences":
      focusedEditor()?.(id);
      break;
    case "tx_commit":
      if (txOpen(active) && active.tx?.status !== "failed") void tabs.endTx(active.id, true);
      break;
    case "tx_rollback":
      if (txOpen(active)) void tabs.endTx(active.id, false);
      break;
    case "toggle_commit_mode":
      if (hasTx(active)) void tabs.setCommitMode(active.id, active.commitMode === "auto" ? "manual" : "auto");
      break;
    case "command_palette":
      ui.setPaletteOpen(!ui.paletteOpen);
      break;
    case "toggle_sidebar":
      ui.setSidebarCollapsed(!ui.sidebarCollapsed);
      break;
    case "history":
      ui.toggleLibrary("history");
      break;
    case "favorites":
      ui.toggleLibrary("favorites");
      break;
    case "save_favorite":
      saveFavoriteFromActiveTab();
      break;
    case "toggle_chart":
      chartToggles.get(tabs.activeId ?? "")?.();
      break;
    case "settings":
      ui.openSettings();
      break;
    case "export":
    case "import_data":
    case "run_sql_file":
    case "dump_database":
      runTransferCommand(id satisfies TransferCommand, tabActions(tabs.activeId)?.exportData);
      break;
    case "generate_data":
      runDatagenCommand();
      break;
    case "export_connections":
      ui.openConnExport();
      break;
    case "import_connections":
      void chooseConnFile();
      break;
    case "open_project":
      void chooseProjectFolder();
      break;
    default:
      if (active?.kind === "design") {
        if (TABLE_COMMANDS.has(id)) tabActions(active.id)?.design?.(id);
        break;
      }
      if (active?.kind === "er" || active?.kind === "status") {
        if (id === "refresh") tabActions(active.id)?.refresh?.();
        break;
      }
      // Redis values: ⌘S saves the value or element being edited, as its 保存 button does.
      if (active?.kind === "redisKey") {
        if (id === "save_edits") runTabSave(active.id);
        break;
      }
      if (active?.kind === "collection") {
        // Document edits: the grid's commands while it has the focus, the rest from anywhere.
        if (id === "save_edits") void tabs.saveEdits(active.id);
        else if (id === "preview_edits") void tabs.previewEdits(active.id);
        else if (id === "discard_edits") tabs.discardEdits(active.id);
        else if (id === "refresh") tabActions(active.id)?.refresh?.();
        else if (id === "undo_edit") tabs.undoEdit(active.id);
        else if (id === "redo_edit") tabs.redoEdit(active.id);
        else if (id === "add_row" || id === "duplicate_row" || id === "delete_rows" || id === "set_null" || id === "set_default") {
          tabActions(active.id)?.table?.command(id);
        }
        break;
      }
      if (active?.kind === "query" || active?.kind === "mongo") {
        // Result edits: save / preview / discard from anywhere in the tab; the rest only
        // while the grid has the focus (the SQL editor keeps ⌘Z, ⌘D, ⌘I…).
        if (id === "save_edits") void tabs.saveEdits(active.id);
        else if (id === "preview_edits") void tabs.previewEdits(active.id);
        else if (id === "discard_edits") tabs.discardEdits(active.id);
        // ⌘I in the editor (not the result grid): 「想查什么？」 (1.9.0).
        else if (id === "add_row" && !editGridFocused()) tabActions(active.id)?.ai?.("generate");
        else if (!editGridFocused()) break;
        else if (id === "undo_edit") tabs.undoEdit(active.id);
        else if (id === "redo_edit") tabs.redoEdit(active.id);
        else if (id === "follow_link") tabActions(active.id)?.table?.follow?.();
        else if (id === "add_row" || id === "duplicate_row" || id === "delete_rows" || id === "set_null" || id === "set_default") {
          tabActions(active.id)?.table?.command(id);
        }
        break;
      }
      if (active?.kind !== "table") break;
      switch (id) {
        case "save_edits":
          void tabs.saveEdits(active.id);
          break;
        case "preview_edits":
          void tabs.previewEdits(active.id);
          break;
        case "discard_edits":
          tabs.discardEdits(active.id);
          break;
        case "refresh":
          void tabs.refreshTable(active.id);
          break;
        case "undo_edit":
          tabs.undoEdit(active.id);
          break;
        case "redo_edit":
          tabs.redoEdit(active.id);
          break;
        case "add_row":
        case "duplicate_row":
        case "delete_rows":
        case "set_null":
        case "set_default":
          tabActions(active.id)?.table?.command(id);
          break;
        case "follow_link":
          tabActions(active.id)?.table?.follow?.();
          break;
      }
  }
}

/** The focus is in an editable grid (query results: the grid, not the SQL editor). */
export function editGridFocused(target: EventTarget | null = document.activeElement): boolean {
  return target instanceof Element && !!target.closest("[data-edit-grid]");
}

/** Keyboard shortcuts handled in the web view (mirrors src-tauri/src/menu.rs). */
export function shortcutFor(e: KeyboardEvent): CommandId | null {
  if (WINDOWS) {
    // F11 alone: full screen, as the ☰ menu says (no Ctrl or Alt, so not a combination).
    if (e.key === "F11" && !e.ctrlKey && !e.altKey && !e.shiftKey && !e.metaKey) return "fullscreen";
    return WINDOWS_COMMANDS.get(windowsKeysOf(e) ?? "") ?? null;
  }
  // ⌃G (DataGrip's key; ⌘D is 复制行 in the 数据 menu, and an editor-only alias).
  if (e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey && e.code === "KeyG") return "select_next_occurrence";
  if (!e.metaKey) return null;
  const k = e.key.toLowerCase();
  const code = e.code;
  if (e.ctrlKey) {
    if (e.shiftKey || e.altKey) return null;
    if (code === "KeyC") return "tx_commit";
    if (code === "KeyR") return "tx_rollback";
    if (code === "KeyE") return "explain_analyze";
    return null;
  }
  if (e.altKey) {
    if (e.shiftKey) return code === "KeyM" ? "data_diff" : null;
    if (code === "KeyS") return "toggle_sidebar";
    if (code === "KeyB") return "favorites";
    if (code === "KeyP") return "preview_edits";
    if (code === "KeyT") return "design_table";
    if (code === "KeyR") return "er_diagram";
    if (code === "KeyA") return "server_status";
    if (code === "KeyU") return "users";
    if (code === "KeyJ") return "schedules";
    if (code === "KeyK") return "agent_activity";
    if (code === "KeyI") return "db_notes";
    if (code === "Digit0") return "toggle_simple_mode";
    if (code === "KeyL") return "format_sql";
    if (code === "KeyC") return "toggle_chart";
    if (code === "KeyN") return "set_null";
    if (code === "KeyE") return "set_default";
    if (code === "ArrowUp") return "add_cursor_above";
    if (code === "ArrowDown") return "add_cursor_below";
    return null;
  }
  if (e.shiftKey) {
    if (code === "KeyL") return "select_all_occurrences";
    if (k === "enter") return "run_all";
    if (code === "KeyD") return "save_favorite";
    if (code === "KeyZ") return "redo_edit";
    if (code === "KeyE") return "export";
    if (code === "KeyI") return "import_data";
    if (code === "KeyO") return "run_sql_file";
    if (code === "KeyN") return "new_table";
    if (code === "KeyM") return "schema_diff";
    return null;
  }
  if (k === "backspace") return "delete_rows";
  switch (code) {
    case "KeyS":
      return "save_edits";
    case "KeyR":
      return "refresh";
    case "KeyI":
      return "add_row";
    case "KeyD":
      return "duplicate_row";
    case "KeyZ":
      return "undo_edit";
    case "KeyE":
      return "explain";
    case "KeyJ":
      return "follow_link";
  }
  switch (k) {
    case "t":
      return "new_query";
    case "w":
      return "close_tab";
    case "k":
      return "command_palette";
    case "n":
      return "new_connection";
    case "y":
      return "history";
    case ",":
      return "settings";
    case "enter":
      return "run";
    default:
      return null;
  }
}

/**
 * ⌥⌘T designs the active table tab's table (else the table selected in the sidebar);
 * ⇧⌘N opens a new table in the selected database / schema (else the active tab's).
 * MySQL, PostgreSQL and SQLite only; views are not designed.
 */
/**
 * Where ⇧⌘N / ⌥⌘T act: the sidebar selection (it follows the active table or designer tab, so
 * it is the latest thing the user pointed at), else the active tab.
 */
export function designPlace(isNew: boolean) {
  const sel = selectedPlace();
  const fromTab = tabPlace();
  if (isNew) return sel ?? fromTab;
  return sel?.table ? sel : fromTab?.table ? fromTab : sel;
}

/**
 * 新手界面 (1.15.0): switching to simple mode keeps unsaved edits and open transactions. Those
 * tabs are marked as being edited (so after saving they stay editable and 「完成编辑」 is
 * there, rather than turning read-only under the user), and a note says so, so nobody thinks
 * the edits were lost. TableTabView marks them too, for tabs that get edits some other way.
 */
export function keepEditsOnSwitch(mode: "simple" | "full") {
  if (mode !== "simple") return;
  const kept = useTabs.getState().tabs.filter((t) => unsavedCount(t) > 0 || txOpen(t));
  const n = useNovice.getState();
  for (const t of kept) if (t.kind === "table") n.setEditing(t.id, true);
  if (kept.length > 0) useUi.getState().showHint(tr("novice.switchKeptEdits", { n: kept.length }));
}

export function openDesigner(isNew: boolean) {
  const place = designPlace(isNew);
  // Nothing to design yet: say what to do rather than nothing (1.15.0, the 更多 panel's 设计表).
  const pickTable = () => useUi.getState().showHint(tr("novice.pickTableFirst"));
  if (!place) return pickTable();
  const conns = useConnections.getState();
  const kind = conns.getConfig(place.connId)?.kind;
  if (!isDesignable(kind)) return pickTable();
  if (conns.status[place.connId]?.state !== "connected") return useUi.getState().showHint(tr("novice.connectFirst"));
  const database = place.database ?? conns.defaultDatabase(place.connId) ?? (kind === "sqlite" ? "main" : null);
  if (!database) return pickTable();
  const schema = kind === "postgres" ? (place.schema ?? "public") : null;
  const tabs = useTabs.getState();
  if (isNew) {
    tabs.openDesign(place.connId, { database, schema, name: "" }, true, place.from);
    return;
  }
  if (!place.table) return pickTable();
  const table = { database, schema, name: place.table };
  const known = allLoadedTables().find(
    (t) => t.connId === place.connId && t.table.database === database && (t.table.schema ?? null) === schema && t.table.name === place.table,
  );
  if (known && known.kind !== "table") return pickTable();
  tabs.openDesign(place.connId, table, false, place.from);
}

/**
 * ⌥⌘A: server status of the connection selected in the sidebar, else of the active tab's.
 */
export function openServerStatus(connId?: string) {
  const tabs = useTabs.getState();
  const active = tabs.tabs.find((t) => t.id === tabs.activeId);
  const id = connId ?? selectedPlace()?.connId ?? (active?.connId || null);
  if (!id || !useConnections.getState().getConfig(id)) return;
  tabs.openStatus(id);
}

/** 数据库体检 (1.13.0) of the connection selected in the sidebar, else the active tab's. */
export function openHealthCheck(connId?: string) {
  const tabs = useTabs.getState();
  const active = tabs.tabs.find((t) => t.id === tabs.activeId);
  const id = connId ?? selectedPlace()?.connId ?? (active?.connId || null);
  if (!id || !useConnections.getState().getConfig(id)) return;
  tabs.openHealth(id);
}

/**
 * 在库里查找 (1.17.0): the database (or schema) selected in the sidebar, else the active tab's.
 * With neither, the panel opens and says to pick one.
 */
export function openFindInDatabase(target?: FindTarget) {
  if (target) return useFind.getState().open(target);
  const place = selectedPlace() ?? tabPlace();
  const tabs = useTabs.getState();
  const active = tabs.tabs.find((t) => t.id === tabs.activeId);
  const connId = place?.connId ?? (active?.connId || null);
  if (!connId || !useConnections.getState().getConfig(connId)) return useFind.getState().open({ connId: "", database: null, schema: null });
  const database = place?.connId === connId ? place.database : useConnections.getState().defaultDatabase(connId);
  useFind.getState().open({ connId, database, schema: place?.connId === connId ? place.schema : null });
}

/** 备份和恢复 (1.12.0) of the connection selected in the sidebar, else the active tab's. */
export function openBackupRestore(connId?: string) {
  const tabs = useTabs.getState();
  const active = tabs.tabs.find((t) => t.id === tabs.activeId);
  const id = connId ?? selectedPlace()?.connId ?? (active?.connId || null);
  if (!id || !useConnections.getState().getConfig(id)) return;
  tabs.openBackup(id);
}

/** 问答 (1.14.0) of the connection selected in the sidebar, else the active tab's. */
export function openQa(connId?: string) {
  const tabs = useTabs.getState();
  const active = tabs.tabs.find((t) => t.id === tabs.activeId);
  const place = selectedPlace();
  const id = connId ?? place?.connId ?? (active?.connId || null);
  if (!id || !useConnections.getState().getConfig(id)) return;
  const database = place?.connId === id && "database" in place ? ((place as { database?: string | null }).database ?? null) : null;
  tabs.openQa(id, { database });
}

/**
 * ⌥⌘I: 库的说明 of the database selected in the sidebar, else the active tab's (Redis: the
 * open database number, else 0). Every kind of connection.
 */
export function openDbNotes(connId?: string, database?: string, focus?: "overview" | "proposals" | "glossary") {
  const conns = useConnections.getState();
  const tabs = useTabs.getState();
  if (connId && database !== undefined) return tabs.openNotes(connId, database, focus ?? null);
  const active = tabs.tabs.find((t) => t.id === tabs.activeId);
  const place = selectedPlace() ?? tabPlace();
  const id = connId ?? place?.connId ?? (active?.connId || null);
  const cfg = id ? conns.getConfig(id) : undefined;
  if (!id || !cfg) return;
  let db: string | null;
  if (cfg.kind === "redis") {
    db = active?.connId === id && (active.kind === "redisKey" || active.kind === "redisConsole") ? String(active.db) : (cfg.database ?? "0");
  } else {
    db = (place?.connId === id ? place.database : null) ?? conns.defaultDatabase(id) ?? (cfg.kind === "sqlite" ? "main" : null);
  }
  if (cfg.kind === "postgres" && !db) db = "postgres";
  if (db === null) return;
  tabs.openNotes(id, db, focus ?? null);
}

/**
 * ⌥⌘U: 用户和权限 of the connection selected in the sidebar, else of the active tab's.
 * SQLite has no users: a line at the bottom says so (1.18.0; Alt+U did nothing there), as it does
 * when there is no connection to open them for.
 */
export function openUsers(connId?: string) {
  const tabs = useTabs.getState();
  const active = tabs.tabs.find((t) => t.id === tabs.activeId);
  const id = connId ?? selectedPlace()?.connId ?? (active?.connId || null);
  const cfg = id ? useConnections.getState().getConfig(id) : undefined;
  if (!id || !cfg) return useUi.getState().showHint(tr("tabs.usersPickConnection"));
  if (cfg.kind === "sqlite") return useUi.getState().showHint(tr("tabs.usersNotInSqlite", { name: cfg.name }));
  tabs.openUsers(id);
}

/**
 * ⌥⌘R: ER diagram of the sidebar selection (else the active tab): a table → centred on it;
 * a database or schema → all of it. MySQL, PostgreSQL and SQLite.
 */
export function openErDiagram() {
  const place = designPlace(false);
  if (!place) return;
  const conns = useConnections.getState();
  const kind = conns.getConfig(place.connId)?.kind;
  if (!isDesignable(kind) || conns.status[place.connId]?.state !== "connected") return;
  const database = place.database ?? conns.defaultDatabase(place.connId) ?? (kind === "sqlite" ? "main" : null);
  if (!database) return;
  const schema = kind === "postgres" ? place.schema : null;
  const known = place.table
    ? allLoadedTables().find(
        (t) =>
          t.connId === place.connId && t.table.database === database && (t.table.schema ?? null) === schema && t.table.name === place.table,
      )
    : undefined;
  const focus = place.table && (!known || known.kind === "table") ? { database, schema, name: place.table } : null;
  useTabs.getState().openEr(place.connId, database, schema, focus);
}

/**
 * ⇧⌘M: the structure comparison tab. The database / schema selected in the sidebar (or the
 * active tab's) is offered as the source when it is a MySQL, PostgreSQL or SQLite one.
 */
export function openSchemaDiff() {
  const place = designPlace(true);
  const conns = useConnections.getState();
  const kind = place ? conns.getConfig(place.connId)?.kind : undefined;
  if (place && isDesignable(kind)) {
    const database = place.database ?? conns.defaultDatabase(place.connId) ?? (kind === "sqlite" ? "main" : null);
    if (database) {
      useTabs.getState().openSchemaDiff({ connId: place.connId, database, schema: kind === "postgres" ? (place.schema ?? "public") : null }, false);
      return;
    }
  }
  useTabs.getState().openSchemaDiff(null, false);
}

/**
 * 保存结构快照…: of the database / schema selected in the sidebar (or the active tab's),
 * which the dialog offers; any other one can be picked there.
 */
export function openSaveSnapshot() {
  const place = designPlace(true);
  const conns = useConnections.getState();
  const kind = place ? conns.getConfig(place.connId)?.kind : undefined;
  if (place && isDesignable(kind)) {
    const database = place.database ?? conns.defaultDatabase(place.connId) ?? (kind === "sqlite" ? "main" : null);
    if (database) {
      useUi.getState().openSnapshotSave({ connId: place.connId, database, schema: kind === "postgres" ? (place.schema ?? "public") : null });
      return;
    }
  }
  useUi.getState().openSnapshotSave(null);
}

/**
 * ⌥⇧⌘M: the data comparison tab, with the sidebar's (or the active tab's) database / schema
 * as the source; a selected table is the only one checked.
 */
export function openDataDiff() {
  const place = designPlace(true);
  const conns = useConnections.getState();
  const kind = place ? conns.getConfig(place.connId)?.kind : undefined;
  if (place && isDesignable(kind)) {
    const database = place.database ?? conns.defaultDatabase(place.connId) ?? (kind === "sqlite" ? "main" : null);
    if (database) {
      const source = { connId: place.connId, database, schema: kind === "postgres" ? (place.schema ?? "public") : null };
      useTabs.getState().openDataDiff({ source }, false);
      return;
    }
  }
  useTabs.getState().openDataDiff(null, false);
}

/** ⇧⌘D: the selection or current statement of the active tab, in the "save favorite" dialog. */
export function saveFavoriteFromActiveTab() {
  const tabs = useTabs.getState();
  const tab = tabs.tabs.find((t) => t.id === tabs.activeId);
  if (!tab || (tab.kind !== "query" && tab.kind !== "mongo" && tab.kind !== "redisConsole")) return;
  const statement = tabActions(tab.id)?.currentText?.().trim() ?? "";
  const cfg = useConnections.getState().getConfig(tab.connId);
  if (!cfg) return;
  useUi.getState().setFavoriteDraft({
    id: "",
    name: defaultFavoriteName(statement),
    folder: null,
    connId: cfg.id,
    connName: cfg.name,
    kind: cfg.kind,
    statement,
  });
}

/** First line of the statement (a leading `-- comment` wins), shortened. */
export function defaultFavoriteName(statement: string): string {
  const comment = /^\s*(?:--|#|\/\/)\s*(.+)/.exec(statement)?.[1]?.trim();
  const first = comment || statement.split("\n").find((l) => l.trim())?.trim() || "";
  return first.length > 40 ? `${first.slice(0, 39)}…` : first;
}

export function connectionName(id: string) {
  return useConnections.getState().getConfig(id)?.name ?? "";
}
