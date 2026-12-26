// 新手界面 (1.15.0): 「更多功能」 — every professional feature simple mode keeps out of sight,
// grouped, one line on what it is for. Each item runs the same command as the full interface's
// menu, so nothing here has a path of its own (confirmations, backups, production limits are
// the commands').
import { LayoutGrid } from "lucide-react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";
import { type CommandId, runCommand, SHORTCUT_LABELS } from "@/lib/commands";
import { useNovice } from "@/stores/novice";
import { type PlainKey, tr } from "@/i18n";

type Item = { id: CommandId; label: PlainKey; desc: PlainKey };

/** The groups (a function: texts follow the language). */
export const moreGroups = (): { title: PlainKey; items: Item[] }[] => [
  {
    title: "novice.groupQuery",
    items: [
      { id: "new_query", label: "novice.moreNewQuery", desc: "novice.moreNewQueryDesc" },
      { id: "history", label: "novice.moreHistory", desc: "novice.moreHistoryDesc" },
      { id: "favorites", label: "novice.moreFavorites", desc: "novice.moreFavoritesDesc" },
    ],
  },
  {
    title: "novice.groupStructure",
    items: [
      { id: "new_table", label: "novice.moreNewTable", desc: "novice.moreNewTableDesc" },
      { id: "design_table", label: "novice.moreDesignTable", desc: "novice.moreDesignTableDesc" },
      { id: "er_diagram", label: "novice.moreEr", desc: "novice.moreErDesc" },
    ],
  },
  {
    title: "novice.groupTransfer",
    items: [
      { id: "export", label: "novice.moreExport", desc: "novice.moreExportDesc" },
      { id: "import_data", label: "novice.moreImport", desc: "novice.moreImportDesc" },
      { id: "run_sql_file", label: "novice.moreSqlFile", desc: "novice.moreSqlFileDesc" },
      { id: "dump_database", label: "novice.moreDump", desc: "novice.moreDumpDesc" },
      { id: "generate_data", label: "novice.moreDatagen", desc: "novice.moreDatagenDesc" },
      { id: "export_connections", label: "novice.moreExportConns", desc: "novice.moreExportConnsDesc" },
      { id: "import_connections", label: "novice.moreImportConns", desc: "novice.moreImportConnsDesc" },
    ],
  },
  {
    title: "novice.groupCompare",
    items: [
      { id: "schema_diff", label: "novice.moreSchemaDiff", desc: "novice.moreSchemaDiffDesc" },
      { id: "data_diff", label: "novice.moreDataDiff", desc: "novice.moreDataDiffDesc" },
      { id: "save_schema_snapshot", label: "novice.moreSnapshot", desc: "novice.moreSnapshotDesc" },
      { id: "schema_snapshots", label: "novice.moreSnapshots", desc: "novice.moreSnapshotsDesc" },
    ],
  },
  {
    title: "novice.groupServer",
    items: [
      { id: "server_status", label: "novice.moreStatus", desc: "novice.moreStatusDesc" },
      { id: "users", label: "novice.moreUsers", desc: "novice.moreUsersDesc" },
    ],
  },
  {
    title: "novice.groupAuto",
    items: [
      { id: "schedules", label: "novice.moreSchedules", desc: "novice.moreSchedulesDesc" },
      { id: "agent_activity", label: "novice.moreAgent", desc: "novice.moreAgentDesc" },
    ],
  },
];

export default function MorePanel() {
  const open = useNovice((s) => s.moreOpen);
  const setOpen = useNovice((s) => s.setMoreOpen);
  const mode = useNovice((s) => s.mode);
  return (
    <Dialog open={open} onOpenChange={setOpen}>
      <DialogContent className="flex max-h-[80vh] max-w-[640px] flex-col gap-3 overflow-y-auto p-5" data-testid="more-panel">
        <DialogTitle className="flex items-center gap-2">
          <LayoutGrid className="size-4 text-muted-foreground" />
          {tr("novice.moreTitle")}
        </DialogTitle>
        <DialogDescription>{tr("novice.moreLead")}</DialogDescription>
        <div className="grid grid-cols-2 gap-x-5 gap-y-4">
          {moreGroups().map((g) => (
            <div key={g.title} className="flex flex-col gap-0.5">
              <div className="mb-0.5 text-[11px] font-semibold tracking-wide text-faint-foreground uppercase">{tr(g.title)}</div>
              {g.items.map((it) => (
                <button
                  key={it.id}
                  className="flex flex-col items-start rounded-md px-2 py-1.5 text-left hover:bg-hover"
                  onClick={() => {
                    setOpen(false);
                    runCommand(it.id);
                  }}
                >
                  <span className="flex w-full items-center gap-2 text-[13px]">
                    {tr(it.label)}
                    {SHORTCUT_LABELS[it.id] && <span className="ml-auto text-[11px] text-faint-foreground">{SHORTCUT_LABELS[it.id]}</span>}
                  </span>
                  <span className="text-[11.5px] leading-snug text-muted-foreground">{tr(it.desc)}</span>
                </button>
              ))}
            </div>
          ))}
        </div>
        {mode === "simple" && (
          <div className="flex items-center justify-between border-t border-border pt-3 text-xs text-muted-foreground">
            <span>{tr("novice.moreSwitchHint")}</span>
            <Button
              variant="secondary"
              size="sm"
              onClick={() => {
                setOpen(false);
                void useNovice.getState().setMode("full");
              }}
            >
              {tr("novice.switchToFull")}
            </Button>
          </div>
        )}
      </DialogContent>
    </Dialog>
  );
}
