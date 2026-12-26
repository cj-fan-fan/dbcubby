// 开源组件 (2.0.0): DBCubby's own license and those of the open-source components in it, as the
// program carries them (src-tauri/src/licenses.rs; THIRD-PARTY-NOTICES.txt is made by
// scripts/third-party-notices.mjs). macOS: 帮助 › 开源组件; Windows: the button in 关于.
// Loaded the first time it opens; the text, about half a megabyte, when it is first shown.
import { useEffect, useState } from "react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogTitle } from "@/components/ui/dialog";
import { tr } from "@/i18n";
import { invoke } from "@/lib/invoke";
import { useUi } from "@/stores/ui";

export default function LicensesDialog() {
  const open = useUi((s) => s.licensesOpen);
  const close = () => useUi.getState().setLicensesOpen(false);
  const [text, setText] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    if (!open || text !== null) return;
    setFailed(false);
    invoke<string>("open_source_licenses").then(
      (t) => (t ? setText(t) : setFailed(true)),
      () => setFailed(true),
    );
  }, [open, text]);
  return (
    <Dialog open={open} onOpenChange={(o) => !o && close()}>
      <DialogContent className="flex h-[80vh] max-w-[760px] flex-col" data-testid="licenses-dialog">
        <div className="flex flex-col gap-1 px-5 pt-4 pb-3">
          <DialogTitle>{tr("licenses.title")}</DialogTitle>
          <DialogDescription className="text-[12.5px]">{tr("licenses.intro")}</DialogDescription>
        </div>
        <pre
          className="selectable mx-5 mb-3 min-h-0 flex-1 overflow-auto rounded-md border border-border p-3 font-mono text-[11.5px] leading-[1.45] whitespace-pre-wrap"
          data-testid="licenses-text"
        >
          {text ?? (failed ? tr("licenses.failed") : tr("licenses.loading"))}
        </pre>
        <DialogFooter>
          <Button autoFocus onClick={close}>
            {tr("common.close")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
