// A connection in the sidebar failed: the plain-language explanation (1.11.0). Loaded the
// first time it opens.
import { Loader2 } from "lucide-react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { plainDo, plainWhat, rawText } from "@/components/novice/PlainError";
import { classify } from "@/lib/plain/classify";
import { useConnections } from "@/stores/connections";
import { useUi } from "@/stores/ui";
import { tr } from "@/i18n";

import { DiagnosisView, useDiagnosis } from "./DiagnosisView";

export default function DiagnosisDialog() {
  const target = useUi((s) => s.diagnosis);
  const close = useUi((s) => s.closeDiagnosis);
  return (
    <Dialog open={target !== null} onOpenChange={(o) => !o && close()}>
      {target && <Body key={`${target.connId}:${target.error.message}`} connId={target.connId} error={target.error} onDone={close} />}
    </Dialog>
  );
}

function Body({ connId, error, onDone }: { connId: string; error: import("@/lib/types").DbError; onDone: () => void }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === connId));
  const name = cfg?.name ?? "";
  // A locked SQLite file has a known cause and nothing to change in the settings: wait and try
  // again (1.15.0).
  const locked = classify(error, cfg?.kind) === "fileLocked";
  const { diagnosis, loading } = useDiagnosis(locked ? null : error, { id: connId });
  const again = () => {
    onDone();
    void useConnections.getState().expandConnection(connId);
  };
  const edit = () => {
    onDone();
    useUi.getState().openEditConnection(connId);
  };
  return (
    <DialogContent className="max-w-[520px]">
      <DialogHeader>
        <DialogTitle>{tr("project.diagnosisTitle", { name })}</DialogTitle>
        <DialogDescription className="sr-only">{error.message}</DialogDescription>
      </DialogHeader>
      <div className="px-5 pb-3 text-[12.5px]">
        {locked ? (
          <div className="flex flex-col gap-1" data-testid="diagnosis-locked">
            <span className="font-medium text-destructive">{plainWhat("fileLocked")}</span>
            <div>
              <span className="text-muted-foreground">{tr("project.diagAction")} · </span>
              {plainDo("fileLocked")}
            </div>
            <details className="mt-0.5">
              <summary className="cursor-default text-muted-foreground">{tr("project.technicalDetails")}</summary>
              <pre className="selectable mt-1 font-mono text-[11px] break-words whitespace-pre-wrap text-muted-foreground">{rawText(error)}</pre>
            </details>
          </div>
        ) : loading ? (
          <Loader2 className="size-4 animate-spin text-muted-foreground" />
        ) : diagnosis ? (
          <DiagnosisView d={diagnosis} />
        ) : (
          <div className="flex flex-col gap-1">
            <span className="text-muted-foreground">{tr("project.diagNone")}</span>
            <span className="selectable font-medium text-destructive">{error.message}</span>
            {error.detail && <span className="selectable break-words text-muted-foreground">{error.detail}</span>}
            {error.hint && <span>{error.hint}</span>}
          </div>
        )}
      </div>
      <DialogFooter>
        <Button variant="secondary" onClick={edit}>
          {tr("conn.editConnection")}
        </Button>
        <Button variant={locked ? "secondary" : "default"} onClick={onDone}>
          {tr("common.close")}
        </Button>
        {locked && (
          <Button data-testid="diagnosis-retry" onClick={again}>
            {tr("backup.retry")}
          </Button>
        )}
      </DialogFooter>
    </DialogContent>
  );
}
