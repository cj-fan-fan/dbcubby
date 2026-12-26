import type { Place } from "@/lib/place";
import { create } from "zustand";

import type { Side } from "@/lib/schemaDiff";
import type { ConnectionConfig, DbError, Favorite, RedisFailover } from "@/lib/types";

/** A pasted connection string, read by the backend (see `src/lib/project.ts`). */
export interface ConnectionPrefill {
  config: ConnectionConfig;
  /** From the string; goes into the dialog's (masked) password field. */
  password: string | null;
  /** Where it came from, for the dialog's note ("file": a dropped SQLite file). */
  source: "paste" | "project" | "file";
  key?: number;
}

export type LibraryPanel = "history" | "favorites";
export type SettingsSection = "general" | "history" | "query" | "editing" | "schedule" | "agent" | "ai" | "backup" | "hosts";

/** The "save as favorite" dialog: a new favorite (empty id) or one being edited. */
export type FavoriteDraft = Pick<Favorite, "id" | "name" | "folder" | "connId" | "connName" | "kind" | "statement" | "chart">;

interface UiState {
  /** `null` = closed; `""` = new connection; otherwise the id being edited. */
  connectionDialog: string | null;
  /** Tab the connection dialog opens on (`null` = 常规). */
  connectionTab: "general" | "ssh" | "ssl" | "agent" | "ai" | null;
  paletteOpen: boolean;
  /** Windows: 关于 DBCubby (1.17.0). */
  aboutOpen: boolean;
  /** 报告问题 (1.17.0). */
  reportOpen: boolean;
  /** 开源组件 (2.0.0). */
  licensesOpen: boolean;
  sidebarCollapsed: boolean;
  /** Redis "new key" dialog target. */
  newKey: { connId: string; db: number; from?: Place | null } | null;
  /** Right-hand panel: query history or favorites. */
  library: LibraryPanel | null;
  settings: SettingsSection | null;
  /** Scroll to this part of the section once it has loaded (1.15.1). */
  settingsSpot: "clients" | null;
  favoriteDraft: FavoriteDraft | null;
  /** A connection refused because the SSH host key changed (shown over the main area). */
  hostKeyAlert: { connId: string; error: DbError } | null;
  /** 导出连接: `preselect` = the connections to tick (`null` = all). */
  connExport: { preselect: string[] | null } | null;
  /** 导入连接 of this .dbconn file (`key` reopens the dialog for the same file). */
  connImport: { path: string; key: number } | null;
  /** 保存结构快照…: of this database / schema (`null`: pick one in the dialog). */
  snapshotSave: { side: Side | null; fixed: boolean; key: number } | null;
  /** 打开项目文件夹 (1.11.0): the folder being read (`key` reopens it). */
  project: { path: string; key: number } | null;
  /** A sidebar connection that failed: its plain-language explanation (1.11.0). */
  diagnosis: { connId: string; error: DbError } | null;
  /** The connection dialog opens prefilled from a pasted connection string. */
  connectionPrefill: ConnectionPrefill | null;
  /** Redis sentinel failovers to tell about (newest last). */
  failovers: (RedisFailover & { at: number })[];
  addFailover: (f: RedisFailover) => void;
  /** A short note at the bottom (「先在左边选一张表」); goes away by itself (1.15.0). */
  hint: { text: string; at: number } | null;
  showHint: (text: string) => void;
  dismissHint: () => void;
  dismissFailover: (at: number) => void;
  /** `from`: where the tree it was asked from was read. */
  setNewKey: (target: { connId: string; db: number; from?: Place | null } | null) => void;
  openNewConnection: () => void;
  openEditConnection: (id: string, tab?: "general" | "ssh" | "ssl" | "agent" | "ai") => void;
  closeConnectionDialog: () => void;
  setPaletteOpen: (open: boolean) => void;
  setAboutOpen: (open: boolean) => void;
  setReportOpen: (open: boolean) => void;
  setLicensesOpen: (open: boolean) => void;
  setSidebarCollapsed: (collapsed: boolean) => void;
  toggleLibrary: (panel: LibraryPanel) => void;
  setLibrary: (panel: LibraryPanel | null) => void;
  openSettings: (section?: SettingsSection, spot?: "clients") => void;
  closeSettings: () => void;
  setFavoriteDraft: (draft: FavoriteDraft | null) => void;
  setHostKeyAlert: (alert: { connId: string; error: DbError } | null) => void;
  openConnExport: (preselect?: string[] | null) => void;
  closeConnExport: () => void;
  openConnImport: (path: string) => void;
  closeConnImport: () => void;
  /** `fixed`: the place is given (sidebar), not picked in the dialog. */
  openSnapshotSave: (side: Side | null, fixed?: boolean) => void;
  closeSnapshotSave: () => void;
  openProject: (path: string) => void;
  openDiagnosis: (connId: string, error: DbError) => void;
  closeDiagnosis: () => void;
  closeProject: () => void;
  /** Opens the new-connection dialog on the form, filled from a pasted string. */
  openPrefilledConnection: (prefill: ConnectionPrefill) => void;
}

export const useUi = create<UiState>((set, get) => ({
  connectionDialog: null,
  connectionTab: null,
  paletteOpen: false,
  aboutOpen: false,
  reportOpen: false,
  licensesOpen: false,
  sidebarCollapsed: false,
  newKey: null,
  library: null,
  settings: null,
  settingsSpot: null,
  favoriteDraft: null,
  hostKeyAlert: null,
  connExport: null,
  connImport: null,
  snapshotSave: null,
  project: null,
  diagnosis: null,
  connectionPrefill: null,
  failovers: [],
  hint: null,
  showHint: (text) => set({ hint: { text, at: Date.now() } }),
  dismissHint: () => set({ hint: null }),
  addFailover: (f) =>
    set((s) => ({ failovers: [...s.failovers.filter((x) => x.connId !== f.connId), { ...f, at: Date.now() }] })),
  dismissFailover: (at) => set((s) => ({ failovers: s.failovers.filter((x) => x.at !== at) })),
  setNewKey: (newKey) => set({ newKey }),
  openNewConnection: () => set({ connectionDialog: "", connectionTab: null, connectionPrefill: null }),
  openEditConnection: (id, tab) => set({ connectionDialog: id, connectionTab: tab ?? null }),
  closeConnectionDialog: () => set({ connectionDialog: null, connectionPrefill: null }),
  setPaletteOpen: (paletteOpen) => set({ paletteOpen }),
  setAboutOpen: (aboutOpen) => set({ aboutOpen }),
  setReportOpen: (reportOpen) => set({ reportOpen }),
  setLicensesOpen: (licensesOpen) => set({ licensesOpen }),
  setSidebarCollapsed: (sidebarCollapsed) => set({ sidebarCollapsed }),
  toggleLibrary: (panel) => set({ library: get().library === panel ? null : panel }),
  setLibrary: (library) => set({ library }),
  openSettings: (section = "general", spot) => set({ settings: section, settingsSpot: spot ?? null }),
  closeSettings: () => set({ settings: null, settingsSpot: null }),
  setFavoriteDraft: (favoriteDraft) => set({ favoriteDraft }),
  setHostKeyAlert: (hostKeyAlert) => set({ hostKeyAlert }),
  openConnExport: (preselect = null) => set({ connExport: { preselect } }),
  closeConnExport: () => set({ connExport: null }),
  openConnImport: (path) => set({ connImport: { path, key: Date.now() } }),
  closeConnImport: () => set({ connImport: null }),
  openSnapshotSave: (side, fixed = false) => set({ snapshotSave: { side, fixed: fixed && !!side, key: Date.now() } }),
  closeSnapshotSave: () => set({ snapshotSave: null }),
  openProject: (path) => set({ project: { path, key: Date.now() } }),
  closeProject: () => set({ project: null }),
  openDiagnosis: (connId, error) => set({ diagnosis: { connId, error } }),
  closeDiagnosis: () => set({ diagnosis: null }),
  openPrefilledConnection: (prefill) =>
    set({ connectionDialog: "", connectionTab: null, connectionPrefill: { ...prefill, key: Date.now() } }),
}));
