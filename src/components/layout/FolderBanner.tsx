// Windows: other accounts on this PC could change the app's data folder (src-tauri/src/folder_guard.rs).
// Says so until the user has checked the addresses and tasks; until then nothing runs by itself.
import { invoke } from "@/lib/invoke";
import { useEffect, useState } from "react";

import { Banner } from "@/components/schemaDiff/shared";
import { Button } from "@/components/ui/button";
import { toDbError } from "@/lib/api";
import { joinSentences, tr } from "@/i18n";

export interface View {
  state: "ok" | "unconfirmed" | "open";
  folder: string;
  links: string[];
  unlinked: { at: string; to: string }[];
  unused: string[];
  linked_files: string[];
}

export default function FolderBanner() {
  const [view, setView] = useState<View | null>(null);
  const [error, setError] = useState<string | null>(null);
  const check = () => invoke<View>("folder_check_get").then(setView, () => {});
  useEffect(() => void check(), []);

  if (!view || view.state === "ok") return null;
  const confirm = async () => {
    setError(null);
    await invoke("folder_check_confirm").catch((e) => setError(toDbError(e).message));
    await check();
  };
  return <FolderNotice view={view} error={error} onConfirm={() => void confirm()} />;
}

/** What the banner says about `view` (not "ok"). */
export function FolderNotice({ view, error, onConfirm }: { view: View; error: string | null; onConfirm: () => void }) {
  const open = view.state === "open";
  // Something was closed; else only links are to be looked at.
  const closed = view.folder !== "";
  return (
    <Banner tone={open ? "error" : "warning"}>
      <div className="flex flex-col gap-1.5">
        <div className="selectable break-words">
          {/* The title is a sentence of its own: a full stop before the text (1.17.0). */}
          <span className="font-medium">
            {tr(open ? "win.folderOpenTitle" : closed ? "win.folderTitle" : "win.folderLinksTitle")}
          </span>
          {tr("win.folderTitleEnd")}
          {joinSentences([
            open || closed ? tr(open ? "win.folderOpen" : "win.folderClosed", { folder: view.folder }) : "",
            view.unused.length > 0 ? tr("win.folderUnused", { links: view.unused.join("  ") }) : "",
            view.linked_files.length > 0 ? tr("win.folderLinkedFiles", { files: view.linked_files.join("  ") }) : "",
            open || closed ? "" : tr("win.folderHeld"),
            view.links.length > 0 ? tr("win.folderLinks", { links: view.links.join("  ") }) : "",
            view.unlinked.length > 0 ? tr("win.folderUnlinked", { links: view.unlinked.map((l) => `${l.at} → ${l.to}`).join("  ") }) : "",
            error ?? "",
          ])}
        </div>
        {!open && (
          <div>
            <Button size="sm" variant="secondary" onClick={onConfirm}>
              {tr("win.folderConfirm")}
            </Button>
          </div>
        )}
      </div>
    </Banner>
  );
}
