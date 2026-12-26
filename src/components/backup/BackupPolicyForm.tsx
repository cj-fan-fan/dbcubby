// A connection's backup settings (1.12.0): back up before changes, scheduled snapshots
// (frequency, how many kept), the last run. Shown on the connection dialog's Backup page
// and in the Backup & Restore tab. Saved as soon as something changes.
import { AlertTriangle } from "lucide-react";
import { useEffect, useState } from "react";

import { selectClass } from "@/components/schemaDiff/shared";
import { Input } from "@/components/ui/input";
import { tr } from "@/i18n";
import { backupApi, type ConnPolicy, errorCodeText, type Every, type PolicyView } from "@/lib/backup";
import { toDbError } from "@/lib/api";
import { formatTime } from "@/lib/utils";

export function BackupPolicyForm({ connId, onError }: { connId: string; onError?: (message: string) => void }) {
  const [view, setView] = useState<PolicyView | null>(null);
  useEffect(() => {
    let live = true;
    backupApi.policyGet(connId).then(
      (v) => live && setView(v),
      (e) => onError?.(toDbError(e).message),
    );
    return () => {
      live = false;
    };
  }, [connId, onError]);
  if (!view) return null;
  const p = view.policy;
  const save = (next: ConnPolicy) => {
    const before = view;
    setView({ ...view, policy: next, legacy: false });
    backupApi.policySet(connId, next).catch((e) => {
      setView(before);
      onError?.(toDbError(e).message);
    });
  };
  const last = p.lastRunMs > 0 ? formatTime(p.lastRunMs) : null;
  return (
    <div className="flex flex-col gap-3 text-[12.5px]">
      <div className="flex flex-col gap-1">
        <label className="inline-flex items-center gap-2 font-medium">
          <input type="checkbox" className="size-3.5 accent-primary" checked={p.beforeChange} onChange={(e) => save({ ...p, beforeChange: e.target.checked })} />
          {tr("backup.beforeChange")}
        </label>
        <div className="pl-5.5 text-muted-foreground">{tr("backup.beforeChangeHint")}</div>
        {!p.beforeChange && (
          <div className="flex items-start gap-1 pl-5.5 text-destructive">
            <AlertTriangle className="mt-0.5 size-3 shrink-0" />
            <span>{tr("backup.beforeChangeOff")}</span>
          </div>
        )}
      </div>
      <div className="flex flex-col gap-1">
        <label className="inline-flex items-center gap-2 font-medium">
          <input type="checkbox" className="size-3.5 accent-primary" checked={p.snapshot} onChange={(e) => save({ ...p, snapshot: e.target.checked })} />
          {tr("backup.snapshots")}
        </label>
        <div className="pl-5.5 text-muted-foreground">{tr("backup.snapshotsHint")}</div>
        <div className="flex flex-wrap items-center gap-2 pl-5.5">
          <span className="text-muted-foreground">{tr("backup.every")}</span>
          <select className={selectClass} disabled={!p.snapshot} value={p.every} onChange={(e) => save({ ...p, every: e.target.value as Every })}>
            <option value="day">{tr("backup.everyDay")}</option>
            <option value="week">{tr("backup.everyWeek")}</option>
            <option value="hours">{tr("backup.everyHours", { hours: p.hours })}</option>
          </select>
          {p.every === "hours" && (
            <Input
              type="number"
              min={1}
              max={720}
              aria-label={tr("backup.hours")}
              className="h-7 w-16 text-[12.5px]"
              disabled={!p.snapshot}
              value={p.hours}
              onChange={(e) => save({ ...p, hours: Math.max(1, Math.min(720, Number(e.target.value) || 1)) })}
            />
          )}
          <span className="ml-2 text-muted-foreground">{tr("backup.keep")}</span>
          <Input
            type="number"
            min={1}
            max={1000}
            aria-label={tr("backup.keep")}
            className="h-7 w-16 text-[12.5px]"
            disabled={!p.snapshot}
            value={p.keep}
            onChange={(e) => save({ ...p, keep: Math.max(1, Math.min(1000, Number(e.target.value) || 1)) })}
          />
        </div>
        <div className="pl-5.5 text-[11.5px] text-muted-foreground">
          {!last ? tr("backup.neverRun") : p.lastOk ? tr("backup.lastRun", { when: last }) : tr("backup.lastRunFailed", { when: last, error: errorCodeText(p.lastError) })}
        </div>
      </div>
    </div>
  );
}
