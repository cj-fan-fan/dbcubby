// 保存结构快照…: the structure of a database / schema now, under a name, to compare with
// later or to restore. Opened from the sidebar (place given), the menu or ⌘K (place picked
// here, the sidebar's selection offered). Loaded the first time it opens.
import { Camera, Check, Loader2 } from "lucide-react";
import { useEffect, useMemo, useState } from "react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { toDbError } from "@/lib/api";
import type { Side } from "@/lib/schemaDiff";
import { defaultName, notifySnapshotsChanged, shownName, type SnapshotMeta, snapshotApi } from "@/lib/schemaSnapshot";
import { useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";

import { SidePicker } from "./shared";
import { tr } from "@/i18n";

export default function SaveSnapshotDialog() {
  const req = useUi((s) => s.snapshotSave);
  const close = () => useUi.getState().closeSnapshotSave();
  return (
    <Dialog open={!!req} onOpenChange={(o) => !o && close()}>
      {req && <Body key={req.key} initial={req.side} fixed={req.fixed} onClose={close} />}
    </Dialog>
  );
}

function Body({ initial, fixed, onClose }: { initial: Side | null; fixed: boolean; onClose: () => void }) {
  const configs = useConnections((s) => s.configs);
  const [side, setSide] = useState<Side | null>(initial);
  const [name, setName] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState<SnapshotMeta | null>(null);
  // The time in the default name is when the dialog opened; the saved one uses the save time.
  const [opened] = useState(() => Date.now());

  const cfg = configs.find((c) => c.id === side?.connId);
  const placeholder = useMemo(() => (cfg && side?.database ? defaultName(cfg.name, side, opened) : tr("schemaDiff.connectionDatabaseTime")), [cfg, side, opened]);
  const ready = !!side?.connId && !!side.database && !busy;

  useEffect(() => setError(null), [side]);

  const submit = async () => {
    if (!side || !ready) return;
    setBusy(true);
    setError(null);
    try {
      const m = await snapshotApi.save(side, name.trim());
      setSaved(m);
      notifySnapshotsChanged();
    } catch (e) {
      setError(toDbError(e).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <DialogContent className="max-w-[560px]">
      <DialogHeader>
        <DialogTitle className="flex items-center gap-2">
          <Camera className="size-4 text-primary" />
          {tr("schemaDiff.saveSchemaSnapshot")}</DialogTitle>
        <DialogDescription>{tr("schemaDiff.recordsDatabasesCurrentSchemaTables")}</DialogDescription>
      </DialogHeader>
      {saved ? (
        <div className="flex items-start gap-2.5 px-5 pb-4 text-[13px]">
          <Check className="mt-0.5 size-4 shrink-0 text-success" />
          <div className="min-w-0">
            <div className="font-medium">{tr("schemaDiff.saved", { saved: shownName(saved) })}</div>
            <div className="mt-0.5 text-xs text-muted-foreground">
              {tr("schemaDiff.objectsTablesViewCompareExport", { objects: saved.objects, tables: saved.tables })}</div>
          </div>
        </div>
      ) : (
        <form
          className="grid grid-cols-[64px_1fr] items-center gap-x-3 gap-y-2.5 px-5 pb-4"
          onSubmit={(e) => {
            e.preventDefault();
            void submit();
          }}
        >
          <Label className="text-right">{tr("tabs.database")}</Label>
          {fixed && side ? (
            <span className="truncate text-[13px]">
              {cfg?.name ?? tr("dataDiff.deletedConnection")} · {side.database}
              {side.schema ? `.${side.schema}` : ""}
            </span>
          ) : (
            <SidePicker label="" value={side} onChange={setSide} />
          )}
          <Label className="text-right">{tr("library.name")}</Label>
          <Input autoFocus value={name} placeholder={placeholder} onChange={(e) => setName(e.target.value)} />
          <span className="col-start-2 -mt-1 text-xs text-muted-foreground">{tr("schemaDiff.ifEmptyConnectionDatabaseTime")}</span>
          {error && <span className="col-start-2 text-xs text-destructive">{error}</span>}
        </form>
      )}
      <DialogFooter>
        {saved ? (
          <>
            <Button
              variant="ghost"
              onClick={() => {
                onClose();
                useTabs.getState().openSnapshots();
              }}
            >
              {tr("schemaDiff.viewSnapshots")}</Button>
            <Button onClick={onClose}>{tr("tabs.done")}</Button>
          </>
        ) : (
          <>
            <Button variant="ghost" onClick={onClose}>
              {tr("tabs.cancel")}</Button>
            <Button onClick={() => void submit()} disabled={!ready}>
              {busy && <Loader2 className="animate-spin" />}
              {tr("schemaDiff.saveSnapshot")}</Button>
          </>
        )}
      </DialogFooter>
    </DialogContent>
  );
}
