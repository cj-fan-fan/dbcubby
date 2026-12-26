// 1.15.1: says once that the app has a new name and the old one can be deleted (never deletes
// it), and warns while the old one is open next to this one. Loaded only when there is something
// to say.
import { FolderSearch } from "lucide-react";

import { Banner } from "@/components/schemaDiff/shared";
import { Button } from "@/components/ui/button";
import { TOOL_NAMES } from "@/lib/agent";
import { transferApi } from "@/lib/transfer";
import { useConnections } from "@/stores/connections";
import { useRenamed } from "@/stores/renamed";
import { useUi } from "@/stores/ui";
import { tr } from "@/i18n";

export default function RenamedBanner() {
  const view = useRenamed((s) => s.view);
  const app = useConnections((s) => s.appInfo?.name ?? "");
  if (!view) return null;
  const old = view.oldName;
  return (
    <>
      {view.running && <Banner tone="warning">{tr("misc.renamedRunning", { old, app })}</Banner>}
      {view.paths.length > 0 && (
        <Banner tone="muted" onClose={() => useRenamed.getState().dismiss()}>
          <div className="flex flex-col gap-1">
            <div>
              <span className="mr-2 font-medium text-foreground">{tr("misc.renamedTitle", { old, app })}</span>
              {tr("misc.renamedMessage", { old, paths: view.paths.join(tr("common.listSep")) })}
            </div>
            {view.tools.length > 0 && <div className="text-warning">{tr("misc.renamedTools", { tools: view.tools.map((t) => TOOL_NAMES[t]).join(tr("common.listSep")) })}</div>}
            <div className="flex flex-wrap gap-1.5">
              {view.tools.length > 0 && (
                <Button size="sm" onClick={() => useUi.getState().openSettings("agent", "clients")}>
                  {tr("misc.renamedUpdateTools")}
                </Button>
              )}
              {view.paths.map((p) => (
                <Button key={p} size="sm" variant="secondary" title={p} onClick={() => void transferApi.revealInFinder(p).catch(() => void useRenamed.getState().load())}>
                  <FolderSearch />
                  {tr("misc.renamedReveal")}
                </Button>
              ))}
            </div>
          </div>
        </Banner>
      )}
    </>
  );
}
