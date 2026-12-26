// Settings › Backups (1.12.0): space used per connection (deleted connections too), the
// limits, where the key lives. Loads the first time the section opens.
import { ArchiveRestore, Trash2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";

import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Input } from "@/components/ui/input";
import { tr } from "@/i18n";
import { api, toDbError } from "@/lib/api";
import { backupApi, BACKUPS_CHANGED, notifyBackupsChanged, type Usage, usageLine } from "@/lib/backup";
import type { BackupSettings as Limits, SettingsInfo } from "@/lib/types";
import { formatBytes } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";

import { KeyPanel } from "./KeyPanel";

const DEFAULTS: Limits = { maxTotalMb: 2048, maxBeforeMb: 200, maxSnapshotMb: 200, introSeen: false };

export default function BackupSettings() {
  const [info, setInfo] = useState<SettingsInfo | null>(null);
  const [usage, setUsage] = useState<Usage | null>(null);
  const [error, setError] = useState<string | null>(null);
  const configs = useConnections((s) => s.configs);

  const loadUsage = useCallback(() => {
    backupApi.usage().then(setUsage, (e) => setError(toDbError(e).message));
  }, []);
  useEffect(() => {
    api.settingsGet().then(setInfo, (e) => setError(toDbError(e).message));
    loadUsage();
    window.addEventListener(BACKUPS_CHANGED, loadUsage);
    return () => window.removeEventListener(BACKUPS_CHANGED, loadUsage);
  }, [loadUsage]);

  const limits = info?.settings.backup ?? DEFAULTS;
  const saveLimit = async (key: "maxTotalMb" | "maxBeforeMb" | "maxSnapshotMb", text: string) => {
    if (!info) return;
    const n = Number.parseInt(text, 10);
    if (!Number.isFinite(n) || n < 1 || n === limits[key]) return;
    const settings = { ...info.settings, backup: { ...limits, [key]: Math.min(n, 1_000_000) } };
    const before = info;
    setInfo({ ...info, settings });
    try {
      await api.settingsSave(settings);
      setError(null);
    } catch (e) {
      setInfo(before);
      setError(toDbError(e).message);
    }
  };

  const deleteAll = async (connId: string, name: string, count: number, bytes: number) => {
    const ok = await confirmAction({
      title: tr("backup.deleteAllTitle", { name }),
      message: tr("backup.deleteAllMessage", { count, size: formatBytes(bytes) }),
      confirmLabel: tr("backup.deleteAllOf"),
      tone: "danger",
    });
    if (!ok) return;
    try {
      const entries = await backupApi.list(connId);
      await backupApi.remove(
        connId,
        entries.filter((e) => e.connId === connId).map((e) => e.id),
      );
      setError(null);
    } catch (e) {
      setError(toDbError(e).message);
    }
    // Also after an error: part of it may be gone (loads the usage here too).
    notifyBackupsChanged();
  };

  const cap = limits.maxTotalMb * 1024 * 1024;
  return (
    <div className="flex flex-col gap-4">
      <section>
        <h3 className="text-[13px] font-semibold">{tr("backup.settingsTitle")}</h3>
        <p className="mt-1 text-xs leading-relaxed text-muted-foreground">{tr("backup.keyNote")}</p>
      </section>
      <KeyPanel onError={setError} bare />
      {usage && (
        <div className="flex flex-col gap-1.5">
          <div className={usageLine(usage, cap).warn ? "text-[13px] leading-relaxed text-warning" : "text-[13px]"}>{usageLine(usage, cap).text}</div>
          {usage.byConn.length > 0 && (
            <table className="w-full text-[12.5px]">
              <thead>
                <tr className="text-left text-[11.5px] text-muted-foreground">
                  <th className="py-1 font-normal">{tr("backup.colConn")}</th>
                  <th className="py-1 text-right font-normal">{tr("backup.colCount")}</th>
                  <th className="py-1 text-right font-normal">{tr("backup.colSize")}</th>
                  <th className="w-24" />
                </tr>
              </thead>
              <tbody>
                {usage.byConn.map((b) => {
                  const live = configs.some((c) => c.id === b.connId);
                  const name = live ? (configs.find((c) => c.id === b.connId)?.name ?? b.connName) : b.connName;
                  return (
                    <tr key={b.connId} className="group border-t border-border/60">
                      <td className="py-1">
                        <span className="truncate">{name || b.connId}</span>
                        {!live && <span className="ml-1.5 text-[11px] text-muted-foreground">{tr("backup.deletedConn")}</span>}
                      </td>
                      <td className="py-1 text-right tabular-nums">{b.count}</td>
                      <td className="py-1 text-right tabular-nums">{formatBytes(b.bytes)}</td>
                      <td className="py-1 text-right">
                        <span className="inline-flex gap-0.5">
                          {live && (
                            <Button
                              variant="ghost"
                              size="icon-sm"
                              title={tr("backup.open")}
                              aria-label={tr("backup.open")}
                              onClick={() => {
                                useUi.getState().closeSettings();
                                useTabs.getState().openBackup(b.connId);
                              }}
                            >
                              <ArchiveRestore />
                            </Button>
                          )}
                          <Button
                            variant="ghost"
                            size="icon-sm"
                            title={tr("backup.deleteAllOf")}
                            aria-label={tr("backup.deleteAllOf")}
                            onClick={() => void deleteAll(b.connId, name || b.connId, b.count, b.bytes)}
                          >
                            <Trash2 />
                          </Button>
                        </span>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          )}
        </div>
      )}
      <div className="grid w-fit grid-cols-[auto_auto_auto] items-center gap-x-2 gap-y-2 text-[13px]">
        {(
          [
            ["maxTotalMb", tr("backup.maxTotal")],
            ["maxBeforeMb", tr("backup.maxBefore")],
            ["maxSnapshotMb", tr("backup.maxSnapshot")],
          ] as const
        ).map(([key, label]) => (
          <LimitRow key={`${key}:${limits[key]}`} label={label} value={limits[key]} disabled={!info} onSave={(t) => void saveLimit(key, t)} />
        ))}
      </div>
      <p className="text-xs leading-relaxed text-muted-foreground">{tr("backup.capHint")}</p>
      {error && <div className="text-xs text-destructive">{error}</div>}
    </div>
  );
}

function LimitRow({ label, value, disabled, onSave }: { label: string; value: number; disabled: boolean; onSave: (text: string) => void }) {
  const [text, setText] = useState(String(value));
  return (
    <>
      <span>{label}</span>
      <Input
        className="w-24"
        inputMode="numeric"
        value={text}
        disabled={disabled}
        onChange={(e) => setText(e.target.value.replace(/[^0-9]/g, ""))}
        onBlur={() => onSave(text)}
        onKeyDown={(e) => e.key === "Enter" && onSave(text)}
      />
      <span className="text-xs text-muted-foreground">{tr("backup.mb")}</span>
    </>
  );
}
