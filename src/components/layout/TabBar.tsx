import { Activity, ArchiveRestore, Bot, Braces, Camera, Command, Diff, Eye, MessagesSquare, GitCompareArrows, KeyRound, NotebookText, Network, PencilRuler, Plus, ShieldCheck, SquareTerminal, Stethoscope, Table2, Terminal, Timer, X } from "lucide-react";

import { useEffect, useRef } from "react";

import { labelHex } from "@/lib/colors";
import { runCommand } from "@/lib/commands";
import { cn } from "@/lib/utils";
import { WINDOWS } from "@/lib/platform";
import { AppMenuButton } from "@/components/layout/AppMenuButton";
import { useConnections } from "@/stores/connections";
import { useNovice } from "@/stores/novice";
import { type Tab, tabBusy, tabDatabase, txOpen, unsavedCount, useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import { tr } from "@/i18n";

const TAB_ICONS = {
  query: SquareTerminal,
  mongo: SquareTerminal,
  table: Table2,
  design: PencilRuler,
  collection: Braces,
  redisKey: KeyRound,
  redisConsole: Terminal,
  er: Network,
  schemaDiff: GitCompareArrows,
  dataDiff: Diff,
  snapshots: Camera,
  schedules: Timer,
  agentActivity: Bot,
  status: Activity,
  users: ShieldCheck,
  notes: NotebookText,
  backup: ArchiveRestore,
  health: Stethoscope,
  qa: MessagesSquare,
} as const;

/** Tabs live in the (overlay) title bar; empty space drags the window. */
export function TabBar() {
  const tabs = useTabs((s) => s.tabs);
  const activeId = useTabs((s) => s.activeId);
  // 新手界面 (1.15.0): in simple mode "+" opens Ask (⌘T still opens a query console).
  const simple = useNovice((s) => s.mode === "simple");
  // The sidebar has the menu button while it is open.
  const collapsed = useUi((s) => s.sidebarCollapsed);

  return (
    <div data-tauri-drag-region className="flex h-10 shrink-0 items-end border-b border-border bg-titlebar pr-2">
      {WINDOWS && collapsed && (
        <div className="flex h-full items-center pl-2">
          <AppMenuButton />
        </div>
      )}
      <div
        className="flex h-full min-w-0 flex-1 items-end gap-px overflow-x-auto pl-1 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
        // More tabs than fit: a mouse wheel scrolls them sideways.
        onWheel={(e) => {
          if (Math.abs(e.deltaY) > Math.abs(e.deltaX)) e.currentTarget.scrollLeft += e.deltaY;
        }}
      >
        {tabs.map((t) => (
          <TabButton key={t.id} tab={t} active={t.id === activeId} />
        ))}
        <button
          className="mb-1.5 ml-1 flex size-6 shrink-0 items-center justify-center rounded-md text-muted-foreground hover:bg-hover hover:text-foreground"
          title={simple ? tr("novice.newQaHint") : tr("layout.newQueryHint")}
          onClick={() => runCommand(simple ? "qa" : "new_query")}
        >
          <Plus className="size-4" />
        </button>
        <div data-tauri-drag-region className="h-full min-w-6 flex-1" />
      </div>
      <button
        className="mb-1.5 flex h-6 shrink-0 items-center gap-1 rounded-md border border-border px-2 text-xs text-muted-foreground hover:bg-hover hover:text-foreground"
        title={tr("layout.commandPalette")}
        onClick={() => runCommand("command_palette")}
      >
        {WINDOWS ? (
          "Ctrl+K"
        ) : (
          <>
            <Command className="size-3" />K
          </>
        )}
      </button>
    </div>
  );
}

function TabButton({ tab, active }: { tab: Tab; active: boolean }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const setActive = useTabs((s) => s.setActive);
  const closeTab = useTabs((s) => s.closeTab);
  const color = labelHex(cfg?.color);
  const prod = cfg?.environment === "prod";
  const busy = tabBusy(tab);
  const Icon = tab.kind === "collection" && tab.readOnly ? Eye : TAB_ICONS[tab.kind];
  const db = tabDatabase(tab);
  const subtitle =
    tab.kind === "table" || tab.kind === "design"
      ? `${cfg?.name ?? ""} · ${tab.table.schema ? `${tab.table.schema}.` : ""}${tab.table.name || tr("layout.newTable")}${tab.kind === "design" ? tr("layout.design") : ""}`
      : tab.kind === "collection"
        ? `${cfg?.name ?? ""} · ${tab.database}.${tab.collection}`
        : tab.kind === "redisKey"
          ? `${cfg?.name ?? ""} · ${db} · ${tab.title}`
          : tab.kind === "schemaDiff"
            ? tr("layout.schemaComparison")
            : tab.kind === "dataDiff"
              ? tr("layout.dataComparison")
              : tab.kind === "snapshots"
                ? tr("layout.schemaSnapshots")
                : tab.kind === "agentActivity"
                  ? tr("layout.agentActivity")
                : tab.kind === "schedules"
                  ? tr("layout.scheduledTasks")
                : tab.kind === "status"
                  ? tr("layout.serverStatus", { name: cfg?.name ?? "" })
                  : tab.kind === "users"
                    ? tr("layout.usersPrivileges", { name: cfg?.name ?? "" })
                  : tab.kind === "notes"
                    ? tr("layout.databaseNotes", { name: cfg?.name ?? "", database: tab.database })
                  : tab.kind === "backup"
                    ? tr("backup.tabTitle", { name: cfg?.name ?? "" })
                  : tab.kind === "health"
                    ? tr("health.tabTitle", { name: cfg?.name ?? "" })
                  : tab.kind === "qa"
                    ? tr("qa.tabTitle", { name: cfg?.name ?? "" })
          : tab.kind === "er"
            ? tr("layout.erDiagram", { name: cfg?.name ?? "", database: tab.database, schema: tab.schema ? `.${tab.schema}` : "", centered: tab.focus ? tr("layout.centered", { focus: tab.focus }) : "" })
            : `${cfg?.name ?? ""}${db ? ` · ${db}` : ""}`;
  const ref = useRef<HTMLDivElement>(null);
  // A tab opened or activated off-screen scrolls into view.
  useEffect(() => {
    if (active) ref.current?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [active]);
  const tx = txOpen(tab) ? tab.tx : null;
  const unsaved = unsavedCount(tab);
  const title = [
    subtitle,
    unsaved > 0 ? tr("layout.unsavedChanges", { unsaved }) : null,
    tx ? (tx.status === "failed" ? tr("layout.transactionWasAbortedMustRolled") : tr("layout.uncommittedTransactionStatementsRun", { statements: tx.statements })) : null,
  ]
    .filter(Boolean)
    .join("\n");

  return (
    <div
      ref={ref}
      role="tab"
      aria-selected={active}
      title={title}
      onMouseDown={(e) => {
        if (e.button === 1) {
          e.preventDefault();
          void closeTab(tab.id);
        } else if (e.button === 0) {
          setActive(tab.id);
        }
      }}
      className={cn(
        "group relative flex h-[30px] max-w-52 min-w-28 shrink-0 items-center gap-1.5 rounded-t-md border border-b-0 pr-1 pl-2.5 text-[12.5px]",
        active
          ? "border-border bg-background text-foreground"
          : "border-transparent text-muted-foreground hover:bg-hover hover:text-foreground",
      )}
    >
      {/* Environment / color stripe: production is always red. */}
      {(prod || color) && (
        <span
          className="absolute inset-x-2 top-0 h-[2px] rounded-b"
          style={{ background: prod ? "var(--prod)" : (color ?? undefined) }}
        />
      )}
      <Icon className={cn("size-3.5 shrink-0", busy && "animate-pulse text-primary")} />
      <span className="truncate">{tab.title}</span>
      {unsaved > 0 && (
        <span aria-label={tr("layout.hasUnsavedChanges")} className="size-[7px] shrink-0 rounded-full border-[1.5px] border-warning" />
      )}
      {tx && (
        <span
          aria-label={tx.status === "failed" ? tr("layout.transactionAborted") : tr("layout.uncommittedTransaction")}
          className={cn(
            "size-[7px] shrink-0 rounded-full ring-2",
            tx.status === "failed" ? "bg-destructive ring-destructive/20" : "bg-warning ring-warning/20",
          )}
        />
      )}
      <button
        title={tr("layout.closeTabW")}
        onMouseDown={(e) => e.stopPropagation()}
        onClick={() => void closeTab(tab.id)}
        className={cn(
          "ml-auto flex size-[18px] shrink-0 items-center justify-center rounded text-muted-foreground hover:bg-active hover:text-foreground",
          active ? "opacity-100" : "opacity-0 group-hover:opacity-100",
        )}
      >
        <X className="size-3" />
      </button>
    </div>
  );
}
