import { FolderOpen, Plus, X } from "lucide-react";
import { lazy, Suspense, useEffect, useState } from "react";

import { AppIcon } from "@/components/layout/AppIcon";
import { Button } from "@/components/ui/button";
import type { DriverInfo } from "@/lib/types";
import { chooseProjectFolder } from "@/lib/commands";
import { type ProjectRecord, projectApi } from "@/lib/project";
import { keysIn } from "@/lib/keys";
import { useConnections } from "@/stores/connections";
import { useNovice } from "@/stores/novice";
import { useUi } from "@/stores/ui";
import { tr } from "@/i18n";

// 新手界面 (1.15.0): the simple-mode home and the first-launch question, loaded when shown.
const SimpleHome = lazy(() => import("@/components/novice/SimpleHome"));

/** The shortcut list on the empty page (a function: texts follow the language). */
const shortcuts = (): [string, string][] => [
  ["⌘T", tr("tabs.newQueryConsoleRedis")],
  ["⌘↵", tr("tabs.runStatement")],
  ["⇧⌘↵", tr("tabs.runAll")],
  ["⌘E / ⌃⌘E", tr("tabs.explainEstimateAnalyze")],
  ["⌥⌘L", tr("palette.formatSQL")],
  ["⌃⌘C", tr("tabs.commitTransaction")],
  ["⌃⌘R", tr("tabs.rollBackTransaction")],
  ["⌘Y", tr("tabs.queryHistory")],
  ["⌥⌘B", tr("palette.favorites")],
  ["⇧⌘D", tr("tabs.saveStatementFavorites")],
  ["⌘J", tr("tabs.goLinkedRowForeignKey")],
  ["⌥⌘C", tr("tabs.gridChart")],
  [tr("tabs.drag"), tr("tabs.columnSelectionAddCursorAbove")],
  ["⌃G / ⇧⌘L", tr("tabs.selectNextAllOccurrences")],
  ["⇧⌘E", tr("tabs.exportTableQueryResults")],
  ["⇧⌘I", tr("tabs.importData")],
  ["⇧⌘O", tr("tabs.runSQLFile")],
  ["⇧⌘N / ⌥⌘T", tr("tabs.newTableDesignTable")],
  ["⇧⌘M", tr("tabs.compareSchemas")],
  ["⌥⇧⌘M", tr("tabs.compareData")],
  ["⌥⌘A", tr("tabs.serverStatus")],
  ["⌥⌘U", tr("tabs.usersPrivileges")],
  ["⌥⌘J", tr("tabs.scheduledTasks")],
  ["⌥⌘K", tr("tabs.agentActivity")],
  ["⌘K", tr("tabs.commandPaletteGoTable")],
  ["⌘W", tr("tabs.closeTab")],
  ["⌘N", tr("tabs.newConnection")],
  ["⌘,", tr("tabs.settings")],
];

/** "支持 MySQL、PostgreSQL、SQLite；MongoDB、Redis 即将支持", from the backend's driver list. */
function supportLine(drivers: DriverInfo[]): string {
  const names = (implemented: boolean) =>
    drivers.filter((d) => d.implemented === implemented).map((d) => d.name).join(tr("tabs.listSep"));
  const ready = names(true);
  const soon = names(false);
  return soon ? tr("tabs.supportsComingSoon", { ready, soon }) : tr("tabs.supports", { ready });
}

/** Project folders opened before (1.11.0): opening one reads it again. */
function RecentProjects() {
  const [list, setList] = useState<ProjectRecord[]>([]);
  useEffect(() => {
    let live = true;
    projectApi.list().then(
      (l) => live && setList(l.slice(0, 5)),
      () => {},
    );
    return () => {
      live = false;
    };
  }, []);
  if (list.length === 0) return null;
  return (
    <div className="flex flex-col items-center gap-1 text-[12.5px]">
      <div className="text-xs text-faint-foreground">{tr("project.recentProjects")}</div>
      {list.map((p) => (
        <div key={p.path} className="group flex items-center gap-1">
          <button className="flex items-center gap-1.5 text-primary hover:underline" title={p.path} onClick={() => useUi.getState().openProject(p.path)}>
            <FolderOpen className="size-3.5" />
            {p.name}
          </button>
          <button
            className="invisible rounded p-0.5 text-muted-foreground group-hover:visible hover:bg-hover"
            title={tr("project.forgetProject")}
            aria-label={tr("project.forgetProject")}
            onClick={() => void projectApi.remove(p.path).then(() => setList((l) => l.filter((x) => x.path !== p.path)))}
          >
            <X className="size-3" />
          </button>
        </div>
      ))}
    </div>
  );
}

export function EmptyState() {
  const hasConnections = useConnections((s) => s.configs.length > 0);
  const loaded = useConnections((s) => s.loaded);
  const appName = useConnections((s) => s.appInfo?.name ?? "");
  const drivers = useConnections((s) => s.appInfo?.drivers);
  const openNew = useUi((s) => s.openNewConnection);
  const simpleHome = useNovice((s) => s.mode === "simple" || s.ask);
  if (!loaded) return null;
  if (simpleHome) {
    return (
      <Suspense fallback={null}>
        <SimpleHome />
      </Suspense>
    );
  }

  if (!hasConnections) {
    return (
      <div data-paste-connection className="flex h-full flex-col items-center justify-center gap-4 p-8 text-center">
        <AppIcon />
        <div>
          <div className="text-[15px] font-semibold">{tr("tabs.welcome", { appName })}</div>
          <div className="mt-1 text-[13px] text-muted-foreground">{tr("tabs.createDatabaseConnectionGetStarted")}</div>
        </div>
        <div className="flex gap-2">
          <Button onClick={() => void chooseProjectFolder()}>
            <FolderOpen />
            {tr("project.openProjectFolder")}
          </Button>
          <Button variant="secondary" onClick={openNew}>
            <Plus />
            {tr("tabs.newConnectionTitle")}
          </Button>
        </div>
        <div className="max-w-[440px] text-xs text-muted-foreground">{tr("project.emptyProjectHint")}</div>
        <RecentProjects />
        {drivers && <div className="text-xs text-faint-foreground">{supportLine(drivers)}</div>}
      </div>
    );
  }

  return (
    <div data-paste-connection className="flex h-full flex-col items-center justify-center-safe gap-5 overflow-auto p-8 text-center">
      <div className="text-[13px] text-muted-foreground">{tr("tabs.doubleClickTableCollectionKey")}</div>
      <div className="flex items-center gap-3">
        <Button variant="secondary" size="sm" onClick={() => void chooseProjectFolder()}>
          <FolderOpen />
          {tr("project.openProjectFolder")}
        </Button>
      </div>
      <RecentProjects />
      <div className="grid grid-cols-[auto_auto] gap-x-6 gap-y-1.5 text-[12.5px]">
        {shortcuts().map(([k, label]) => (
          <div key={k} className="contents">
            <kbd className="text-right font-sans text-muted-foreground">{keysIn(k)}</kbd>
            <span className="text-left text-foreground/80">{label}</span>
          </div>
        ))}
      </div>
    </div>
  );
}
