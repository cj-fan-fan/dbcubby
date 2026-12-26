// The backup key's state (1.12.0): when the Keychain item is gone while old backups are there,
// says so plainly (no new key is made behind the user's back) and offers "Set Old Backups Aside
// and Start Over"; the folders set aside are listed and can be deleted one by one.
import { FolderArchive, KeyRound, Trash2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";

import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { useHoldAfterRun } from "@/hooks/useClickHold";
import { tr } from "@/i18n";
import { toDbError } from "@/lib/api";
import { BACKUPS_CHANGED, backupApi, type KeyState, notifyBackupsChanged } from "@/lib/backup";
import { cn, formatBytes, formatTime } from "@/lib/utils";

/** `bare`: inside a page that has its own padding (Settings), not a band of the tab. */
export function KeyPanel({ onError, bare }: { onError: (m: string) => void; bare?: boolean }) {
  const [ks, setKs] = useState<KeyState | null>(null);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const load = useCallback(() => {
    backupApi.keyState().then(setKs, () => {});
  }, []);
  useEffect(() => {
    load();
    window.addEventListener(BACKUPS_CHANGED, load);
    return () => window.removeEventListener(BACKUPS_CHANGED, load);
  }, [load]);
  // The second click of a double-click on 用现在的密钥打开 would find nothing left to move and say
  // that none of the backups opens, over what the first click moved: it is held for a moment.
  const recoverHold = useHoldAfterRun(busy);
  if (!ks || (!ks.lost && ks.setAside.length === 0)) return null;

  const startOver = async () => {
    const ok = await confirmAction({
      title: tr("backup.startOverTitle"),
      message: tr("backup.startOverMessage"),
      confirmLabel: tr("backup.startOverTitle"),
      tone: "danger",
    });
    if (!ok) return;
    setBusy(true);
    try {
      setKs(await backupApi.startOver());
      notifyBackupsChanged();
    } catch (e) {
      onError(toDbError(e).message);
    } finally {
      setBusy(false);
    }
  };

  const recover = async () => {
    setBusy(true);
    try {
      const r = await backupApi.recoverSetAside();
      setNotice(r.moved === 0 ? tr("backup.recoveredNone") : r.kept > 0 ? tr("backup.recoveredSome", { moved: r.moved, kept: r.kept }) : tr("backup.recovered", { moved: r.moved }));
      notifyBackupsChanged();
    } catch (e) {
      onError(toDbError(e).message);
    } finally {
      setBusy(false);
    }
  };

  const remove = async (name: string, atMs: number) => {
    const ok = await confirmAction({
      title: tr("backup.setAsideDeleteTitle"),
      message: tr("backup.setAsideDeleteMessage", { when: formatTime(atMs) }),
      confirmLabel: tr("users.deleteVerb"),
      tone: "danger",
    });
    if (!ok) return;
    try {
      setKs(await backupApi.setAsideDelete(name));
    } catch (e) {
      onError(toDbError(e).message);
    }
  };

  return (
    <div className={cn("flex shrink-0 flex-col gap-2 text-[12.5px]", !bare && "border-b border-border px-4 py-3")}>
      {ks.lost && (
        <div className="flex flex-col gap-1.5 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2">
          <div className="flex items-center gap-1.5 font-medium text-destructive">
            <KeyRound className="size-3.5" />
            {ks.changed ? tr("backup.keyChangedTitle") : tr("backup.keyLostTitle")}
          </div>
          <div className="leading-relaxed text-foreground/85">{ks.changed ? tr("backup.keyChangedMessage") : tr("backup.keyLostMessage")}</div>
          <div>
            <Button size="sm" variant="destructive" disabled={busy} onClick={() => void startOver()}>
              {tr("backup.startOver")}
            </Button>
          </div>
        </div>
      )}
      {ks.setAside.length > 0 && (
        <div className="flex flex-col gap-1">
          <div className="flex items-center gap-1.5 text-[12px] font-medium">
            <FolderArchive className="size-3.5 text-muted-foreground" />
            {tr("backup.setAsideTitle")}
          </div>
          <div className="text-[11.5px] text-muted-foreground">{tr("backup.setAsideHint")}</div>
          {!ks.lost && (
            <div className="flex items-center gap-2">
              <Button size="sm" variant="secondary" disabled={busy} hold={recoverHold} title={tr("backup.recoverSetAsideHint")} onClick={() => void recover()}>
                {tr("backup.recoverSetAside")}
              </Button>
              {notice && <span className="text-[11.5px] text-muted-foreground">{notice}</span>}
            </div>
          )}
          <ul className="flex flex-col">
            {ks.setAside.map((s) => (
              <li key={s.name} className="group flex items-center gap-3 border-b border-border/60 py-1 last:border-0">
                <span className="tabular-nums">{formatTime(s.atMs)}</span>
                <span className="text-muted-foreground">{tr("backup.setAsideFiles", { count: s.files, size: formatBytes(s.bytes) })}</span>
                <span className="selectable truncate font-mono text-[11px] text-muted-foreground">set-aside/{s.name}</span>
                <button className="ml-auto rounded p-1 hover:bg-active" title={tr("backup.setAsideDeleteTitle")} onClick={() => void remove(s.name, s.atMs)}>
                  <Trash2 className="size-3.5" />
                </button>
              </li>
            ))}
          </ul>
        </div>
      )}
    </div>
  );
}
