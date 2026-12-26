import { ArrowDownUp, FileInput, FileOutput, LayoutGrid, Plus, Search, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { runCommand } from "@/lib/commands";
import { cn } from "@/lib/utils";
import { WINDOWS } from "@/lib/platform";
import { AppMenuButton } from "@/components/layout/AppMenuButton";
import { useConnections } from "@/stores/connections";
import { useNovice } from "@/stores/novice";
import { useUi } from "@/stores/ui";

import { ConnectionTree } from "./ConnectionTree";
import { tr } from "@/i18n";

export function Sidebar() {
  const filter = useConnections((s) => s.filter);
  const setFilter = useConnections((s) => s.setFilter);
  const openNew = useUi((s) => s.openNewConnection);
  const input = useRef<HTMLInputElement>(null);
  const simple = useNovice((s) => s.mode === "simple");

  return (
    <div data-paste-connection className="flex h-full flex-col bg-sidebar text-sidebar-foreground">
      {/* Title bar area: traffic lights sit on the left (overlay title bar); on Windows, the menu. */}
      <div data-tauri-drag-region className={cn("flex h-10 shrink-0 items-center justify-end gap-0.5 pr-2", WINDOWS ? "pl-2" : "pl-[78px]")}>
        {WINDOWS && (
          <div className="mr-auto">
            <AppMenuButton />
          </div>
        )}
        {!simple && <TransferMenu />}
        <button
          title={tr("sidebar.newConnectionN")}
          onClick={openNew}
          className="flex size-6 items-center justify-center rounded-md text-muted-foreground hover:bg-hover hover:text-foreground"
        >
          <Plus className="size-4" />
        </button>
      </div>
      <div className="px-2 pb-2">
        <div className="relative">
          <Search className="pointer-events-none absolute top-1/2 left-2 size-3.5 -translate-y-1/2 text-faint-foreground" />
          <input
            ref={input}
            value={filter}
            onChange={(e) => setFilter(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") setFilter("");
            }}
            placeholder={tr("sidebar.filterConnectionsTablesKeys")}
            spellCheck={false}
            className="h-[26px] w-full rounded-md border border-transparent bg-active pr-6 pl-7 text-[12.5px] placeholder:text-faint-foreground focus:border-primary/60 focus:bg-input focus:ring-[3px] focus:ring-primary/15"
          />
          {filter && (
            <button
              className="absolute top-1/2 right-1.5 -translate-y-1/2 rounded-full p-0.5 text-faint-foreground hover:text-foreground"
              onClick={() => {
                setFilter("");
                input.current?.focus();
              }}
              title={tr("sidebar.clear")}
            >
              <X className="size-3" />
            </button>
          )}
        </div>
      </div>
      <ConnectionTree />
      {simple && (
        <div className="shrink-0 border-t border-border px-2 py-1.5">
          <button
            data-testid="sidebar-more"
            onClick={() => useNovice.getState().setMoreOpen(true)}
            className="flex h-7 w-full items-center gap-2 rounded-md px-2 text-[12.5px] text-muted-foreground hover:bg-hover hover:text-foreground"
          >
            <LayoutGrid className="size-3.5" />
            {tr("novice.moreFeaturesButton")}
          </button>
        </div>
      )}
    </div>
  );
}

/** 导入 / 导出连接: moving the saved connections to another Mac. */
function TransferMenu() {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  const empty = useConnections((s) => s.configs.length === 0);

  useEffect(() => {
    if (!open) return;
    const down = (e: MouseEvent) => {
      if (!ref.current?.contains(e.target as Node)) setOpen(false);
    };
    const key = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(false);
    };
    window.addEventListener("mousedown", down, true);
    window.addEventListener("keydown", key, true);
    return () => {
      window.removeEventListener("mousedown", down, true);
      window.removeEventListener("keydown", key, true);
    };
  }, [open]);

  const pick = (id: "import_connections" | "export_connections") => {
    setOpen(false);
    runCommand(id);
  };

  return (
    <div ref={ref} className="relative">
      <button
        title={tr("sidebar.importExportConnections")}
        aria-label={tr("sidebar.importExportConnections")}
        aria-expanded={open}
        onClick={() => setOpen((o) => !o)}
        className={cn(
          "flex size-6 items-center justify-center rounded-md text-muted-foreground hover:bg-hover hover:text-foreground",
          open && "bg-active text-foreground",
        )}
      >
        <ArrowDownUp className="size-3.5" />
      </button>
      {open && (
        <div
          role="menu"
          className="absolute top-full right-0 z-50 mt-1 w-56 rounded-md border border-border bg-popover p-1 text-popover-foreground shadow-popover"
        >
          <MenuItem icon={<FileInput />} label={tr("sidebar.importConnections")} hint={tr("sidebar.openDbconnFile")} onClick={() => pick("import_connections")} />
          <MenuItem
            icon={<FileOutput />}
            label={tr("sidebar.exportConnections")}
            hint={tr("sidebar.includePasswordsEncrypted")}
            disabled={empty}
            onClick={() => pick("export_connections")}
          />
        </div>
      )}
    </div>
  );
}

function MenuItem({
  icon,
  label,
  hint,
  disabled,
  onClick,
}: {
  icon: React.ReactNode;
  label: string;
  hint: string;
  disabled?: boolean;
  onClick: () => void;
}) {
  return (
    <button
      role="menuitem"
      disabled={disabled}
      onClick={onClick}
      className="flex w-full items-start gap-2 rounded-[5px] px-2 py-1 text-left hover:bg-hover disabled:pointer-events-none disabled:opacity-45 [&_svg]:mt-0.5 [&_svg]:size-3.5 [&_svg]:shrink-0 [&_svg]:text-muted-foreground"
    >
      {icon}
      <span className="flex flex-col">
        <span className="text-[12.5px]">{label}</span>
        <span className="text-[10.5px] text-muted-foreground">{hint}</span>
      </span>
    </button>
  );
}
