// 结构快照: the saved snapshots by connection and database, newest first; manual and
// automatic ones (saved before a structure sync or a designer save). Compare one with its
// live database, restore it (a structure comparison with the snapshot as the source), rename,
// export to a file, import one, delete. Loaded the first time the tab opens.
import { useLocalDraft } from "@/lib/localDrafts";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { Camera, Check, FileDown, FileUp, GitCompareArrows, Pencil, RotateCcw, Search, Trash2, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useState } from "react";

import { DbIcon } from "@/components/connection/DbIcon";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Input } from "@/components/ui/input";
import { api, toDbError } from "@/lib/api";
import {
  formatSize,
  formatTime,
  groupSnapshots,
  notifySnapshotsChanged,
  originSide,
  rowName,
  shownName,
  SNAPSHOT_FILTERS,
  type SnapshotMeta,
  SNAPSHOTS_CHANGED,
  snapshotApi,
  snapshotSide,
} from "@/lib/schemaSnapshot";
import type { SettingsInfo } from "@/lib/types";
import { cn } from "@/lib/utils";
import { saveDialog } from "@/lib/saveDialog";
import { useConnections } from "@/stores/connections";
import { type SnapshotsTab, useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";

import { Banner } from "./shared";
import { tr } from "@/i18n";

export default function SnapshotsTabView({ tab, active }: { tab: SnapshotsTab; active: boolean }) {
  const configs = useConnections((s) => s.configs);
  const patchTab = useTabs((s) => s.patchTab);
  const [list, setList] = useState<SnapshotMeta[] | null>(null);
  const [query, setQuery] = useState("");
  const [renaming, setRenaming] = useState<string | null>(null);
  useLocalDraft(renaming !== null, tr("settings.draftTab", { title: tab.title }));
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [settings, setSettings] = useState<SettingsInfo | null>(null);

  const load = useCallback(() => {
    snapshotApi.list().then(setList, (e) => setError(toDbError(e).message));
  }, []);

  useEffect(() => {
    load();
    window.addEventListener(SNAPSHOTS_CHANGED, load);
    return () => window.removeEventListener(SNAPSHOTS_CHANGED, load);
  }, [load]);
  // Automatic snapshots appear while the tab is in the background: read again when shown.
  useEffect(() => {
    if (active) load();
  }, [active, load]);
  useEffect(() => {
    api.settingsGet().then(setSettings, () => {});
  }, [active]);

  useEffect(() => {
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(null), 2500);
    return () => window.clearTimeout(t);
  }, [notice]);

  useEffect(() => {
    patchTab(tab.id, { status: list ? { text: tr("schemaDiff.schemaSnapshots", { listCount: list.length }), tone: "muted" } : null });
  }, [list, tab.id, patchTab]);

  const connName = useCallback((id: string, fallback: string) => configs.find((c) => c.id === id)?.name ?? fallback, [configs]);
  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!list) return [];
    if (!q) return list;
    return list.filter((m) => [shownName(m), m.connName, m.database, m.schema ?? "", m.reason ?? ""].some((x) => x.toLowerCase().includes(q)));
  }, [list, query]);
  const groups = useMemo(() => groupSnapshots(filtered, connName), [filtered, connName]);

  const toggleAuto = async (autoSnapshot: boolean) => {
    if (!settings) return;
    const next = { ...settings.settings, autoSnapshot };
    setSettings({ ...settings, settings: next });
    try {
      await api.settingsSave(next);
    } catch (e) {
      setSettings(settings);
      setError(toDbError(e).message);
    }
  };

  const importFile = async () => {
    const path = await openDialog({ title: tr("schemaDiff.importSchemaSnapshot"), multiple: false, directory: false, filters: SNAPSHOT_FILTERS });
    if (typeof path !== "string") return;
    try {
      const m = await snapshotApi.importFrom(path);
      setNotice(tr("schemaDiff.imported", { m: shownName(m) }));
      notifySnapshotsChanged();
    } catch (e) {
      setError(toDbError(e).message);
    }
  };

  const exportOne = async (m: SnapshotMeta) => {
    const base = shownName(m).replace(/[/\\:*?"<>|]+/g, "-").replace(/\s+/g, " ").trim();
    const path = await saveDialog({ title: tr("schemaDiff.exportSchemaSnapshot"), defaultPath: `${base}.json`, filters: SNAPSHOT_FILTERS });
    if (!path) return;
    try {
      await snapshotApi.exportTo(m.id, path);
      setNotice(tr("schemaDiff.exported", { path }));
    } catch (e) {
      setError(toDbError(e).message);
    }
  };

  const remove = async (m: SnapshotMeta) => {
    const ok = await confirmAction({
      title: tr("schemaDiff.deleteSchemaSnapshot"),
      message: tr("schemaDiff.deleteCantUndoneExportedFiles", { m: shownName(m) }),
      tone: "danger",
      confirmLabel: tr("users.deleteVerb"),
    });
    if (!ok) return;
    try {
      await snapshotApi.remove([m.id]);
      notifySnapshotsChanged();
    } catch (e) {
      setError(toDbError(e).message);
    }
  };

  const rename = async (m: SnapshotMeta, name: string) => {
    setRenaming(null);
    if (name.trim() === m.name.trim()) return;
    try {
      await snapshotApi.rename(m.id, name);
      notifySnapshotsChanged();
    } catch (e) {
      setError(toDbError(e).message);
    }
  };

  // 对比: what changed since the snapshot (the live database as the source, read only).
  // 恢复: the snapshot as the source, the live database as the target; the sync restores it.
  const compareWithLive = (m: SnapshotMeta) => useTabs.getState().openSchemaDiff(originSide(m), true, snapshotSide(m), true);
  const restore = (m: SnapshotMeta) => useTabs.getState().openSchemaDiff(snapshotSide(m), true, originSide(m), true);

  return (
    <div className={cn("flex h-full min-h-0 flex-col bg-background", !active && "hidden")}>
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border px-3 py-2">
        <div className="relative w-[240px]">
          <Search className="pointer-events-none absolute top-1/2 left-2 size-3.5 -translate-y-1/2 text-muted-foreground" />
          <Input className="h-7 pl-7 text-[12.5px]" placeholder={tr("schemaDiff.searchNamesConnectionsDatabases")} value={query} onChange={(e) => setQuery(e.target.value)} />
        </div>
        <label className="ml-2 inline-flex items-center gap-1.5 text-[12.5px] whitespace-nowrap" title={tr("schemaDiff.savesSnapshotDatabaseBeforeRunning")}>
          <input type="checkbox" className="size-3.5 accent-primary" checked={settings?.settings.autoSnapshot ?? true} disabled={!settings} onChange={(e) => void toggleAuto(e.target.checked)} />
          {tr("schemaDiff.saveAutomaticallyBeforeSchemaChanges")}</label>
        <div className="ml-auto flex items-center gap-1.5">
          <Button variant="ghost" size="sm" onClick={() => void importFile()}>
            <FileUp />
            {tr("schemaDiff.import")}</Button>
          <Button size="sm" onClick={() => useUi.getState().openSnapshotSave(null)}>
            <Camera />
            {tr("schemaDiff.saveSnapshotMenu")}</Button>
        </div>
      </div>
      {error && (
        <Banner tone="error" onClose={() => setError(null)}>
          {error}
        </Banner>
      )}
      {notice && <Banner tone="success">{notice}</Banner>}
      <div className="min-h-0 flex-1 overflow-auto">
        {list && list.length === 0 ? (
          <div className="flex h-full flex-col items-center justify-center gap-3 px-8 text-center">
            <Camera className="size-8 text-muted-foreground/60" />
            <div className="text-[14px] font-medium">{tr("schemaDiff.noSchemaSnapshotsYet")}</div>
            <div className="max-w-[480px] text-[12.5px] leading-relaxed text-muted-foreground">
              {tr("schemaDiff.snapshotRecordsDatabasesSchemaOne")}</div>
          </div>
        ) : (
          groups.map((g) => {
            const live = configs.some((c) => c.id === g.connId);
            return (
              <section key={g.key} className="border-b border-border">
                <div className="sticky top-0 z-[1] flex items-center gap-2 bg-muted/60 px-3 py-1.5 text-[12.5px] backdrop-blur">
                  <DbIcon kind={g.kind} className="size-3.5" />
                  <span className="font-medium">{g.connName}</span>
                  <span className="text-muted-foreground">·</span>
                  <span className="font-mono text-[12px]">{g.place}</span>
                  <span className="text-[11.5px] text-muted-foreground">{tr("schemaDiff.itemsCountLabel", { itemsCount: g.items.length })}</span>
                  {!live && <span className="text-[11.5px] text-warning">{tr("schemaDiff.connectionDeletedOnlyComparedOther")}</span>}
                </div>
                {g.items.map((m) => (
                  <Row
                    key={m.id}
                    m={m}
                    live={live}
                    renaming={renaming === m.id}
                    onRenameStart={() => setRenaming(m.id)}
                    onRename={(n) => void rename(m, n)}
                    onRenameCancel={() => setRenaming(null)}
                    onCompare={() => compareWithLive(m)}
                    onRestore={() => restore(m)}
                    onExport={() => void exportOne(m)}
                    onDelete={() => void remove(m)}
                  />
                ))}
              </section>
            );
          })
        )}
        {list && list.length > 0 && groups.length === 0 && <div className="px-3 py-6 text-center text-[12.5px] text-muted-foreground">{tr("schemaDiff.noSnapshotsMatch", { query })}</div>}
      </div>
    </div>
  );
}

function Row(props: {
  m: SnapshotMeta;
  live: boolean;
  renaming: boolean;
  onRenameStart: () => void;
  onRename: (name: string) => void;
  onRenameCancel: () => void;
  onCompare: () => void;
  onRestore: () => void;
  onExport: () => void;
  onDelete: () => void;
}) {
  const { m } = props;
  const [draft, setDraft] = useState(m.name);
  useEffect(() => setDraft(m.name), [m.name, props.renaming]);
  return (
    <div className="group grid grid-cols-[minmax(0,1fr)_128px_150px_64px_auto] items-center gap-3 px-3 py-1.5 pl-8 text-[12.5px] hover:bg-hover">
      <div className="flex min-w-0 items-center gap-2">
        {props.renaming ? (
          <form
            className="flex min-w-0 flex-1 items-center gap-1"
            onSubmit={(e) => {
              e.preventDefault();
              props.onRename(draft);
            }}
          >
            <Input
              autoFocus
              className="h-6 text-[12.5px]"
              value={draft}
              placeholder={shownName({ ...m, name: "" })}
              onChange={(e) => setDraft(e.target.value)}
              onKeyDown={(e) => e.key === "Escape" && props.onRenameCancel()}
              onFocus={(e) => e.currentTarget.select()}
            />
            <Button type="submit" variant="ghost" size="icon-sm" title={tr("schemaDiff.saveName")}>
              <Check />
            </Button>
            <Button type="button" variant="ghost" size="icon-sm" title={tr("tabs.cancel")} onClick={props.onRenameCancel}>
              <X />
            </Button>
          </form>
        ) : (
          <>
            <span className="truncate" title={shownName(m)}>
              {rowName(m)}
            </span>
            {m.auto ? (
              <span className="shrink-0 rounded bg-muted px-1.5 py-px text-[10.5px] text-muted-foreground" title={tr("schemaDiff.savedAutomaticallyBeforeSchemaChange")}>
                {tr("schemaDiff.autoReason", { reason: m.reason ? ` · ${m.reason}` : "" })}
              </span>
            ) : (
              <span className="shrink-0 rounded bg-primary/10 px-1.5 py-px text-[10.5px] text-primary">{tr("tabs.manual")}</span>
            )}
          </>
        )}
      </div>
      <span className="font-mono text-[11.5px] text-muted-foreground tabular-nums">{formatTime(m.createdAt)}</span>
      <span className="text-muted-foreground">
        {tr("schemaDiff.objectsTables", { objects: m.objects, tables: m.tables })}</span>
      <span className="text-right text-[11.5px] text-muted-foreground tabular-nums">{formatSize(m.size)}</span>
      <div className="flex items-center gap-0.5 opacity-70 group-hover:opacity-100">
        <Button variant="ghost" size="sm" disabled={!props.live} title={props.live ? tr("schemaDiff.whatChangedDatabaseSinceSnapshot") : tr("schemaDiff.connectionDeleted")} onClick={props.onCompare}>
          <GitCompareArrows />
          {tr("explain.compare")}</Button>
        <Button
          variant="ghost"
          size="sm"
          disabled={!props.live}
          title={props.live ? tr("schemaDiff.restoreDatabasesSchemaSnapshotCompar") : tr("schemaDiff.connectionDeleted")}
          onClick={props.onRestore}
        >
          <RotateCcw />
          {tr("schemaDiff.restore")}</Button>
        <Button variant="ghost" size="icon-sm" title={tr("library.rename")} onClick={props.onRenameStart}>
          <Pencil />
        </Button>
        <Button variant="ghost" size="icon-sm" title={tr("schemaDiff.exportFile")} onClick={props.onExport}>
          <FileDown />
        </Button>
        <Button variant="ghost" size="icon-sm" title={tr("users.deleteVerb")} onClick={props.onDelete}>
          <Trash2 />
        </Button>
      </div>
    </div>
  );
}
