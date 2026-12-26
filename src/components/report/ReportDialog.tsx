// 报告问题 (1.17.0): the whole report as it will be saved, two boxes for what is left out by
// default, and 保存… (the system's save panel). Nothing is sent: there is no network code here or
// in the commands it calls. 打开反馈页面 (1.18.0) opens the public page in the browser with nothing
// added; what may not be posted there is said beside it. Loaded the first time it opens.
import { AlertCircle, Check, ExternalLink, Loader2 } from "lucide-react";
import { useEffect, useState } from "react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogTitle } from "@/components/ui/dialog";
import { toDbError } from "@/lib/api";
import { failedCommands, openSitePage, reportFile, reportSave, reportText } from "@/lib/report";
import { saveDialog } from "@/lib/saveDialog";
import { useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import { tr } from "@/i18n";

/** Server versions the window has seen, and the databases open in tabs, by connection. */
function seen(): { versions: Record<string, string>; databases: Record<string, string[]> } {
  const versions: Record<string, string> = {};
  for (const [id, st] of Object.entries(useConnections.getState().status)) {
    if (st.serverVersion) versions[id] = st.serverVersion;
  }
  const databases: Record<string, string[]> = {};
  for (const t of useTabs.getState().tabs) {
    const tab = t as { connId?: string; database?: unknown; table?: { database?: unknown } };
    const db = typeof tab.database === "string" ? tab.database : typeof tab.table?.database === "string" ? tab.table.database : null;
    if (!tab.connId || !db) continue;
    const list = (databases[tab.connId] ??= []);
    if (!list.includes(db)) list.push(db);
  }
  return { versions, databases };
}

export default function ReportDialog() {
  const open = useUi((s) => s.reportOpen);
  const close = () => useUi.getState().setReportOpen(false);
  const app = useConnections((s) => s.appInfo?.name) ?? "DBCubby";
  const [names, setNames] = useState(false);
  const [raw, setRaw] = useState(false);
  const [text, setText] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (!open) return;
    let live = true;
    setText(null);
    setError(null);
    setSaved(null);
    reportText({ names, raw, ...seen(), errors: failedCommands() }).then(
      (t) => live && setText(t),
      (e) => live && setError(toDbError(e).message),
    );
    return () => {
      live = false;
    };
  }, [open, names, raw]);

  const save = async () => {
    if (text === null || saving) return;
    setSaving(true);
    setSaved(null);
    setError(null);
    try {
      const path = await saveDialog(reportFile(app, tr("report.fileType")));
      if (path) {
        await reportSave(path, text);
        setSaved(path);
      }
    } catch (e) {
      setError(tr("report.saveFailed", { message: toDbError(e).message }));
    } finally {
      setSaving(false);
    }
  };

  const feedback = () => {
    setError(null);
    openSitePage("feedback").catch((e) => setError(tr("report.feedbackFailed", { message: toDbError(e).message })));
  };

  return (
    <Dialog open={open} onOpenChange={(o) => !o && close()}>
      <DialogContent className="flex max-h-[85vh] max-w-[680px] flex-col" data-testid="report-dialog">
        <div className="flex min-h-0 flex-1 flex-col gap-2.5 px-5 pt-5">
          <DialogTitle className="text-[15px]">{tr("report.title")}</DialogTitle>
          <DialogDescription className="text-[12.5px] leading-relaxed text-muted-foreground">{tr("report.intro")}</DialogDescription>
          <div className="flex flex-col gap-1.5 text-[12.5px]">
            <label className="flex items-center gap-2">
              <input type="checkbox" className="accent-primary" checked={names} onChange={(e) => setNames(e.target.checked)} data-testid="report-names" />
              {tr("report.names")}
            </label>
            <label className="flex items-start gap-2">
              <input type="checkbox" className="mt-0.5 accent-primary" checked={raw} onChange={(e) => setRaw(e.target.checked)} data-testid="report-raw" />
              <span>
                {tr("report.raw")}
                <span className="ml-1.5 text-muted-foreground">{tr("report.rawHint")}</span>
              </span>
            </label>
          </div>
          {text === null && !error ? (
            <div className="flex h-64 items-center justify-center gap-2 text-[12.5px] text-muted-foreground">
              <Loader2 className="size-3.5 animate-spin" />
              {tr("report.generating")}
            </div>
          ) : (
            <textarea
              readOnly
              value={text ?? ""}
              spellCheck={false}
              className="selectable min-h-64 flex-1 resize-none rounded-md border border-border bg-background p-2.5 font-mono text-[11.5px] leading-relaxed whitespace-pre text-foreground"
              data-testid="report-text"
            />
          )}
          {error && (
            <div className="flex items-start gap-1.5 text-[12px] text-destructive">
              <AlertCircle className="mt-px size-3.5 shrink-0" />
              <span className="selectable">{error}</span>
            </div>
          )}
          {saved && (
            <div className="flex min-w-0 items-start gap-1.5 text-[12px] text-muted-foreground" data-testid="report-saved">
              <Check className="mt-px size-3.5 shrink-0 text-success" />
              <span className="selectable min-w-0 break-all">{tr("report.saved", { path: saved })}</span>
            </div>
          )}
          <div className="flex items-start gap-3 border-t border-border pt-2.5">
            <Button variant="secondary" size="sm" onClick={feedback} data-testid="report-feedback">
              <ExternalLink />
              {tr("report.feedback")}
            </Button>
            <p className="min-w-0 text-[11.5px] leading-relaxed text-muted-foreground">{tr("report.feedbackHint")}</p>
          </div>
        </div>
        <DialogFooter>
          <Button variant="secondary" onClick={close}>
            {tr("common.close")}
          </Button>
          <Button autoFocus disabled={text === null || saving} onClick={() => void save()} data-testid="report-save">
            {saving && <Loader2 className="animate-spin" />}
            {tr("report.save")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
