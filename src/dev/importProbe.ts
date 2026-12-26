// Debug builds only (imported behind `import.meta.env.DEV`, so release bundles never contain it).
// ⌃⌥I opens the import wizard with the file whose path is on the clipboard, for the active
// tab's connection (a table tab: into that table). For walkthroughs driven from outside the
// app, which can put a path on the clipboard but cannot drive the system's open panel in the
// background.
import { readText } from "@/lib/clipboard";
import { useTabs } from "@/stores/tabs";
import { useTransfers } from "@/stores/transfers";

export function installImportProbe(): void {
  window.addEventListener(
    "keydown",
    (e) => {
      if (!(e.ctrlKey && e.altKey && !e.metaKey && e.code === "KeyI")) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      void readText().then((text) => {
        const file = text.trim();
        if (!file.startsWith("/")) return;
        const { tabs, activeId } = useTabs.getState();
        const tab = tabs.find((t) => t.id === activeId);
        if (!tab) return;
        const table = tab.kind === "table" ? tab.table : null;
        const database = table ? table.database : "database" in tab && typeof tab.database === "string" ? tab.database : null;
        useTransfers.getState().openImport({ connId: tab.connId, database, schema: table?.schema ?? null, table: table?.name ?? null, file });
      });
    },
    true,
  );
}
