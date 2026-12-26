// 备份和恢复 (1.12.0): one tab per connection. The backups (newest first), the restore preview
// of the selected one (what changes, what is kept, what can't be), restore and undo, export to
// a plain file, delete; scheduled snapshots and their settings; the hosting provider's own
// backups; the outside changes found before. Loaded the first time the tab opens.
import { AlertTriangle, ArchiveRestore, Camera, Copy, FileDown, Filter, Settings2, Square, Trash2, Undo2, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { DbIcon } from "@/components/connection/DbIcon";
import { Banner } from "@/components/schemaDiff/shared";
import { Button } from "@/components/ui/button";
import { useHoldAfterRun } from "@/hooks/useClickHold";
import { confirmAction, type ConfirmOptions } from "@/components/ui/confirm";
import { tr } from "@/i18n";
import { toDbError } from "@/lib/api";
import { writeText } from "@/lib/clipboard";
import {
  BACKUPS_CHANGED,
  backupApi,
  changeRef,
  entryContent,
  leftOutNotes,
  notBackedUpNotes,
  noticeText,
  driftSentence,
  type DriftReport,
  type Entry,
  filterText,
  hasFilterTable,
  namesText,
  notifyBackupsChanged,
  type Outcome,
  outcomeText,
  type TableDone,
  type PolicyView,
  secondsShown,
  sourceText,
  sourceTitle,
  tableText,
  type Unfinished,
  repairedLine,
  unfinishedHint,
  unfinishedLines,
  unknownOwnSentence,
  type Usage,
  usageLine,
} from "@/lib/backup";
import { cn, formatBytes, formatCount, formatMs, formatTime } from "@/lib/utils";
import { saveDialog } from "@/lib/saveDialog";
import { useConnections } from "@/stores/connections";
import { type BackupTab, useTabs } from "@/stores/tabs";

import { BackupPolicyForm } from "./BackupPolicyForm";
import { KeyPanel } from "./KeyPanel";
import { Items, PreviewPane } from "./PreviewPane";
import { ProviderNote } from "./ProviderNote";

const KEEP_BEFORE_CHANGE_MS = 7 * 24 * 3600 * 1000;

const contentLine = (e: Entry) => `${entryContent(e)} · ${tr("backup.tablesCount", { count: e.tables.length })}`;

/** Exporting writes a file and changes nothing in the database: no "changes data" line. */
export function exportConfirm(auth: boolean): ConfirmOptions {
  return {
    title: tr("backup.exportTitle"),
    message: [tr("backup.exportWarning"), auth ? tr("backup.exportAuthWarning") : ""].filter(Boolean).join("\n\n"),
    confirmLabel: tr("backup.exportButton"),
    tone: "danger",
    summary: null,
  };
}

export default function BackupTabView({ tab, active }: { tab: BackupTab; active: boolean }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const patchTab = useTabs((s) => s.patchTab);
  const [list, setList] = useState<Entry[] | null>(null);
  // (Kept in the tab: a language switch draws this view anew.)
  const [selected, setSelected] = useState<string | null>(tab.focus?.entryId ?? null);
  const [focusTable, setFocusTable] = useState<string | null>(tab.focus?.table ?? null);
  const [policy, setPolicy] = useState<PolicyView | null>(null);
  // 立即快照 comes back where Stop was: a second click meant for Stop doesn't take another snapshot.
  const snapshotHold = useHoldAfterRun(!!policy?.running);
  const [showSettings, setShowSettings] = useState(false);
  const [drift, setDrift] = useState<DriftReport[]>([]);
  const [error, setError] = useState<string | null>(null);
  // Kept apart so it goes away by itself once the list loads again (e.g. after "start over").
  const [listError, setListError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  // What to do before loading an exported file, and what it leaves out: stays until closed.
  const [exportNotes, setExportNotes] = useState<string[]>([]);
  const [tableFilter, setTableFilter] = useState(tab.table);
  // All connections' usage: says so when the total is over the limit and can't come down.
  const [allUsage, setAllUsage] = useState<Usage | null>(null);

  const load = useCallback(() => {
    backupApi.list(tab.connId).then(
      (l) => {
        setList([...l].sort((a, b) => b.createdMs - a.createdMs));
        setListError(null);
      },
      (e) => {
        const err = toDbError(e);
        // The key panel below says the key is lost (with what to do): no second red band.
        setListError(err.code === "BACKUP_KEY_LOST" ? null : err.message);
      },
    );
    backupApi.policyGet(tab.connId).then(setPolicy, () => {});
    backupApi.driftLog(tab.connId).then(setDrift, () => {});
    backupApi.usage().then(setAllUsage, () => {});
  }, [tab.connId]);

  useEffect(() => {
    load();
    window.addEventListener(BACKUPS_CHANGED, load);
    return () => window.removeEventListener(BACKUPS_CHANGED, load);
  }, [load]);
  useEffect(() => {
    if (active) load();
  }, [active, load]);
  // Opened again from a menu or "Restore from snapshot": filter and pre-select.
  useEffect(() => setTableFilter(tab.table), [tab.focusNonce, tab.table]);
  useEffect(() => {
    if (tab.focus?.entryId) setSelected(tab.focus.entryId);
    setFocusTable(tab.focus?.table ?? null);
  }, [tab.focusNonce, tab.focus]);
  // A snapshot running: look again until it is done.
  useEffect(() => {
    if (!policy?.running) return;
    const t = window.setInterval(() => {
      backupApi.policyGet(tab.connId).then((p) => {
        setPolicy(p);
        if (!p.running) load();
      }, () => {});
    }, 1000);
    return () => window.clearInterval(t);
  }, [policy?.running, tab.connId, load]);
  // A snapshot that left something out says so for longer.
  const noticeMs = useRef(4000);
  useEffect(() => {
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(null), noticeMs.current);
    noticeMs.current = 4000;
    return () => window.clearTimeout(t);
  }, [notice]);

  const shown = useMemo(() => {
    if (!list) return [];
    if (!tableFilter) return list;
    return list.filter((e) => hasFilterTable(e, tableFilter));
  }, [list, tableFilter]);
  // Two of the same name made the same minute show their seconds (as what names one does).
  const seconds = useMemo(() => secondsShown(list ?? []), [list]);
  // Identical backups share one file: count its size once (as the settings page does).
  const usage = useMemo(() => (list ? { count: list.length, bytes: [...new Map(list.map((e) => [e.file, e.size])).values()].reduce((n, s) => n + s, 0) } : null), [list]);

  useEffect(() => {
    patchTab(tab.id, { status: usage ? { text: tr("backup.usageLine", { count: usage.count, size: formatBytes(usage.bytes) }), tone: "muted" } : null });
  }, [usage, tab.id, patchTab]);

  const entry = shown.find((e) => e.id === selected) ?? null;

  const snapshot = async () => {
    setError(null);
    setPolicy((p) => (p ? { ...p, running: true } : p));
    try {
      const e = await backupApi.snapshotNow(tab.connId);
      const notes = notBackedUpNotes(e);
      if (notes.length > 0) noticeMs.current = 15000;
      setNotice(notes.length > 0 ? tr("backup.snapshotDoneNotes", { size: formatBytes(e.size), notes: notes.join(tr("common.sentenceSep")) }) : tr("backup.snapshotDone", { size: formatBytes(e.size) }));
      notifyBackupsChanged();
    } catch (e) {
      const err = toDbError(e);
      if (err.code !== "BACKUP_CANCELLED") setError(err.message);
    } finally {
      backupApi.policyGet(tab.connId).then(setPolicy, () => {});
    }
  };

  const exportOne = async (e: Entry) => {
    const auth = e.tables.some((t) => t.schema === "auth" && t.name === "users" && !t.structureOnly);
    const ok = await confirmAction(exportConfirm(auth));
    if (!ok) return;
    const sql = e.kind === "postgres" || e.kind === "mysql" || e.kind === "sqlite";
    const stamp = new Date(e.createdMs).toISOString().slice(0, 16).replace(/[:T]/g, "-");
    const base = `${(cfg?.name ?? "backup").replace(/[/\\:*?"<>|]+/g, "-")}-${stamp}`;
    const path = await saveDialog({
      title: tr("backup.exportTitle"),
      defaultPath: `${base}.${sql ? "sql" : "jsonl"}`,
      filters: [sql ? { name: "SQL", extensions: ["sql"] } : { name: "JSON Lines", extensions: ["jsonl"] }],
    });
    if (!path) return;
    try {
      const out = await backupApi.exportTo(tab.connId, e.id, path);
      setExportNotes(out.notes);
      setNotice(tr("backup.exported", { count: out.files.length, path: out.files[0] ?? path }));
    } catch (err) {
      setError(toDbError(err).message);
    }
  };

  const remove = async (e: Entry) => {
    // A scheduled task's backups aren't kept for 7 days.
    const recent = e.source.type === "beforeChange" && !e.source.task && Date.now() - e.createdMs < KEEP_BEFORE_CHANGE_MS;
    const ok = await confirmAction({
      title: tr("backup.deleteTitle"),
      message: [tr("backup.deleteMessage", { when: formatTime(e.createdMs, seconds.has(e.id)) }), recent ? tr("backup.deleteRecent") : ""].filter(Boolean).join("\n\n"),
      confirmLabel: tr("users.deleteVerb"),
      tone: "danger",
    });
    if (!ok) return;
    try {
      await backupApi.remove(tab.connId, [e.id]);
      if (selected === e.id) pick(null);
      setError(null);
    } catch (err) {
      setError(toDbError(err).message);
    }
    // Also after an error: part of it may be gone.
    notifyBackupsChanged();
  };

  const pick = (entryId: string | null, table: string | null = null) => {
    setSelected(entryId);
    setFocusTable(table);
    patchTab(tab.id, { focus: entryId ? { entryId, table } : null });
  };

  const restoreFrom = (entryId: string, table: string) => {
    pick(entryId, table);
    setTableFilter(null);
  };

  return (
    <div className={cn("flex h-full min-h-0 flex-col bg-background", !active && "hidden")}>
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border px-3 py-2">
        {cfg && <DbIcon kind={cfg.kind} className="size-3.5" />}
        <span className="text-[13px] font-medium">{cfg?.name}</span>
        {usage && <span className="text-[11.5px] text-muted-foreground">{tr("backup.usageLine", { count: usage.count, size: formatBytes(usage.bytes) })}</span>}
        {tableFilter && (
          <span className="ml-2 inline-flex items-center gap-1 rounded-md border border-border bg-muted px-1.5 py-0.5 text-[11.5px]">
            <Filter className="size-3" />
            {tr("backup.filterTable", { table: filterText(tableFilter, cfg?.kind) })}
            <button className="opacity-70 hover:opacity-100" title={tr("backup.showAll")} onClick={() => setTableFilter(null)}>
              <X className="size-3" />
            </button>
          </span>
        )}
        <div className="ml-auto flex items-center gap-1.5">
          {policy?.running ? (
            <>
              <span className="text-[12px] text-muted-foreground">{tr("backup.snapshotRunning")}</span>
              <Button key="stop" variant="secondary" size="sm" onClick={() => void backupApi.cancel(tab.connId)}>
                <Square />
                {tr("backup.cancelSnapshot")}
              </Button>
            </>
          ) : (
            <Button key="snapshot" variant="secondary" size="sm" hold={snapshotHold} onClick={() => void snapshot()}>
              <Camera />
              {tr("backup.snapshotNow")}
            </Button>
          )}
          <Button variant={showSettings ? "secondary" : "ghost"} size="sm" onClick={() => setShowSettings((s) => !s)}>
            <Settings2 />
            {tr("backup.settingsLink")}
          </Button>
        </div>
      </div>
      {error && (
        <Banner tone="error" onClose={() => setError(null)}>
          {error}
        </Banner>
      )}
      {listError && !error && (
        <Banner tone="error" onClose={() => setListError(null)}>
          {listError}
        </Banner>
      )}
      {notice && <Banner tone="success">{notice}</Banner>}
      {exportNotes.length > 0 && (
        <Banner tone="warning" onClose={() => setExportNotes([])}>
          {exportNotes.map((n) => (
            <div key={n}>{n}</div>
          ))}
        </Banner>
      )}
      {allUsage?.stuckOverLimit && <Banner tone="warning">{usageLine(allUsage, allUsage.limitBytes ?? 0).text}</Banner>}
      {(policy?.repaired ?? []).length > 0 && (
        <Banner
          tone="success"
          onClose={() => {
            setPolicy((p) => (p ? { ...p, repaired: [] } : p));
            backupApi.dismissRepaired(tab.connId).catch((e) => setError(toDbError(e).message));
          }}
        >
          {(policy?.repaired ?? []).map((r) => (
            <div key={`${r.database}.${r.table}`}>{repairedLine(r)}</div>
          ))}
        </Banner>
      )}
      {(policy?.unfinished ?? []).length > 0 && (
        <UnfinishedBanner
          items={policy?.unfinished ?? []}
          onRetry={async () => {
            setError(null);
            try {
              const left = await backupApi.retryLeftovers(tab.connId);
              setPolicy((p) => (p ? { ...p, unfinished: left } : p));
              if (left.length === 0) setNotice(tr("backup.unfinishedFixed"));
            } catch (e) {
              setError(toDbError(e).message);
            }
          }}
        />
      )}
      <KeyPanel onError={setError} />
      {policy?.provider && <ProviderNote provider={policy.provider} />}
      {showSettings && (
        <div className="shrink-0 border-b border-border px-4 py-3">
          <BackupPolicyForm connId={tab.connId} onError={setError} />
        </div>
      )}
      <div className="flex min-h-0 flex-1">
        <div className="flex w-[46%] min-w-[340px] flex-col border-r border-border">
          <div className="@container min-h-0 flex-1 overflow-auto">
            {list && shown.length === 0 ? (
              <div className="flex flex-col items-center justify-center gap-2 px-8 py-16 text-center">
                <ArchiveRestore className="size-8 text-muted-foreground/60" />
                <div className="text-[14px] font-medium">{tr("backup.noBackups")}</div>
                <div className="max-w-[420px] text-[12.5px] leading-relaxed text-muted-foreground">{tr("backup.noBackupsHint")}</div>
              </div>
            ) : (
              <table className="w-full text-[12.5px]">
                <thead className="sticky top-0 z-[1] bg-muted/80 text-left text-[11.5px] text-muted-foreground backdrop-blur">
                  <tr>
                    <th className="px-3 py-1.5 font-normal">{tr("backup.colTime")}</th>
                    <th className="px-2 py-1.5 font-normal">{tr("backup.colSource")}</th>
                    <th className="hidden px-2 py-1.5 font-normal @[28rem]:table-cell">{tr("backup.colContent")}</th>
                    <th className="py-1.5 pr-3 pl-2 text-right font-normal">{tr("backup.colSize")}</th>
                    <th className="w-0 p-0" />
                  </tr>
                </thead>
                  {shown.map((e) => (
                    <BackupRow key={e.id} entry={e} seconds={seconds.has(e.id)} selected={selected === e.id} onPick={() => pick(e.id)} onExport={() => void exportOne(e)} onDelete={() => void remove(e)} />
                  ))}
              </table>
            )}
          </div>
          <DriftLog reports={drift} entries={list ?? []} onRestore={restoreFrom} />
        </div>
        <div className="min-h-0 min-w-0 flex-1 overflow-auto">
          {entry ? (
            <PreviewPane key={`${entry.id}:${focusTable ?? ""}`} entry={entry} seconds={seconds.has(entry.id)} connId={tab.connId} focusTable={focusTable} onError={setError} />
          ) : (
            <div className="flex h-full items-center justify-center px-8 text-center text-[12.5px] text-muted-foreground">{tr("backup.pickBackup")}</div>
          )}
        </div>
      </div>
    </div>
  );
}

/**
 * One backup. Its result and warnings take a line of their own under it, the whole width (in the
 * Source column of a small window they were one or two words a line); a narrow list (a window
 * 900 wide) shows what is in the backup under what it was made before, not in a column beside it.
 * Its time to the second with `seconds` (see `secondsShown`).
 */
export function BackupRow({ entry: e, seconds = false, selected, onPick, onExport, onDelete }: { entry: Entry; seconds?: boolean; selected: boolean; onPick: () => void; onExport: () => void; onDelete: () => void }) {
  const notes = leftOutNotes(e);
  const outcome = outcomeText(e);
  const more = !!outcome || notes.length > 0 || !!e.damaged;
  return (
    <tbody className={cn("group cursor-default border-b border-border/60", selected ? "bg-selection" : "hover:bg-hover")} onClick={onPick}>
      <tr className="align-top">
        <td className="px-3 py-1.5 whitespace-nowrap tabular-nums">{formatTime(e.createdMs, seconds)}</td>
        <td className="w-full max-w-0 px-2 py-1.5">
          {/* Two lines, so the table's name isn't cut off; all of it on hover. */}
          <div className="line-clamp-2 break-words" title={sourceTitle(e)}>
            {sourceText(e)}
          </div>
          <div className="truncate text-[11.5px] text-muted-foreground @[28rem]:hidden" title={contentLine(e)}>{contentLine(e)}</div>
        </td>
        <td className="hidden px-2 py-1.5 text-muted-foreground @[28rem]:table-cell">
          {/* A narrow window keeps room for what the backup was made before. */}
          <div className="max-w-[14vw] truncate" title={contentLine(e)}>{contentLine(e)}</div>
        </td>
        <td className="py-1.5 pr-3 pl-2 text-right whitespace-nowrap tabular-nums text-muted-foreground"><span className="group-hover:invisible">{formatBytes(e.size)}</span></td>
        <td className="relative w-0 p-0">
          <span className="invisible absolute top-1/2 right-1 inline-flex -translate-y-1/2 gap-0.5 rounded-md bg-popover shadow-sm group-hover:visible">
            <button className="rounded p-1 hover:bg-active" title={tr("backup.exportMenu")} onClick={(ev) => (ev.stopPropagation(), onExport())}>
              <FileDown className="size-3.5" />
            </button>
            <button className="rounded p-1 hover:bg-active" title={tr("backup.deleteTitle")} onClick={(ev) => (ev.stopPropagation(), onDelete())}>
              <Trash2 className="size-3.5" />
            </button>
          </span>
        </td>
      </tr>
      {more && (
        <tr>
          <td colSpan={5} className="px-3 pb-1.5 text-[11.5px]">
            {outcome && <div className={e.outcome === "uncertain" ? "text-warning" : "text-muted-foreground"}>{outcome}</div>}
            {notes.map((n) => (
              <div key={n} className="text-warning">{n}</div>
            ))}
            {e.damaged && (
              <div className="flex items-center gap-1 text-destructive">
                <AlertTriangle className="size-3 shrink-0" />
                {tr("backup.damaged", { why: e.damaged })}
              </div>
            )}
          </td>
        </tr>
      )}
    </tbody>
  );
}

function DriftLog({ reports, entries, onRestore }: { reports: DriftReport[]; entries: Entry[]; onRestore: (entryId: string, table: string) => void }) {
  const known = new Set(entries.map((e) => e.id));
  return (
    <details className="shrink-0 border-t border-border text-[12.5px]" open={reports.length > 0}>
      <summary className="cursor-default px-3 py-1.5 text-[12px] font-medium select-none">
        {tr("backup.driftLogTitle")} {reports.length > 0 && <span className="text-muted-foreground">({reports.length})</span>}
      </summary>
      <div className="max-h-56 overflow-auto px-3 pb-2">
        {reports.length === 0 ? (
          <div className="text-muted-foreground">{tr("backup.driftLogEmpty")}</div>
        ) : (
          reports.map((r) => (
            <div key={r.foundMs} className="border-b border-border/60 py-1.5 last:border-0">
              <div className="text-[11.5px] text-muted-foreground tabular-nums">{formatTime(r.foundMs)}</div>
              {r.changes.some((c) => !c.own) && <div className="selectable">{driftSentence(r)}</div>}
              {unknownOwnSentence(r) && <div className="text-[11.5px] text-muted-foreground">{unknownOwnSentence(r)}</div>}
              <div className="mt-0.5 flex flex-wrap gap-1.5">
                {r.changes
                  .filter((c) => !c.own && c.backup && known.has(c.backup))
                  .map((c) => (
                    <button key={changeRef(c) + c.what} className="text-[11.5px] text-primary hover:underline" onClick={() => onRestore(c.backup as string, changeRef(c))}>
                      {tr("backup.restoreFromSnapshot")} · {tableText({ schema: c.schema, name: c.table })}
                    </button>
                  ))}
              </div>
            </div>
          ))
        )}
      </div>
    </details>
  );
}

/** The table wasn't there and was made without rows. */
const madeEmpty = (t: Outcome["tables"][number]) => (t.notices ?? []).some((n) => n.code === "structureMade" || n.code === "partitionsApart");

/** Something wasn't put back as it was in the backup: what hangs on a table, or keys. */
export const hasLost = (o: Outcome) => o.tables.some((t) => t.lost.length > 0 || (t.lostKeyCount ?? (t.lostKeys ?? []).length) > 0);

/** What of table `t` wasn't put back as in the backup: what hangs on it, and each key with
 *  what became of it and the server's answer; then `next`, what to do about the keys. */
export function LostLines({ t, next }: { t: TableDone; next: string }) {
  const keys = t.lostKeys ?? [];
  const count = t.lostKeyCount ?? keys.length;
  const gone = t.goneKeyCount ?? 0;
  return (
    <>
      <Items title={tr("backup.lostDoneTitle")} items={t.lost} tone="warn" />
      {count > 0 && (
        <div className="text-[11.5px] text-warning">
          <div>{gone > 0 ? tr("backup.restoreDoneLostKeysGone", { count, gone }) : tr("backup.restoreDoneLostKeys", { count })}</div>
          <ul className="selectable ml-3 mt-0.5 flex max-h-48 flex-col gap-0.5 overflow-auto">
            {keys.map((k, i) => (
              <li key={i} className="break-all">
                <span className="font-mono text-foreground">{k.name}</span>
                <span>{` · ${tr(k.gone ? "backup.lostKeyGone" : k.partly ? "backup.lostKeyPartly" : "backup.lostKeyNotRestored")}`}</span>
                <div className="text-muted-foreground">{k.reason}</div>
              </li>
            ))}
          </ul>
          {count > keys.length && <div>{tr("backup.lostKeysMore", { count: count - keys.length })}</div>}
          <div className="mt-0.5">{next}</div>
        </div>
      )}
    </>
  );
}

/** What to do about the keys of table `t` a restore didn't put back. Keys that are gone (by their
 *  count: the list may not show them all): their old values are in the "before restore" backup,
 *  named by its time to the second (a restore tried again makes another the same minute). */
function restoreNext(o: Outcome, t: TableDone): string {
  const gone = (t.goneKeyCount ?? 0) > 0;
  return gone && o.beforeCreatedMs != null ? tr("backup.lostKeysNextGone", { time: formatTime(o.beforeCreatedMs, true) }) : tr("backup.lostKeysNext");
}

/** "Restored in 1.2 s" and the table lines, with the undo button; when something couldn't be
 *  put back, not green: what, and what to do next. */
export function RestoreDone({ outcome, onUndo, undoing, docs = false, keys = false }: { outcome: Outcome; docs?: boolean; keys?: boolean; onUndo: (() => void) | null; undoing: boolean }) {
  const lost = hasLost(outcome);
  return (
    <div className={cn("flex flex-col gap-1.5 rounded-md border px-3 py-2 text-[12.5px]", lost ? "border-warning/40 bg-warning/10" : "border-success/40 bg-success/10")}>
      <div className={cn("font-medium", lost ? "text-warning" : "text-success")}>{tr(lost ? "backup.restoreDoneLost" : "backup.restoreDone", { time: formatMs(outcome.elapsedMs) })}</div>
      {outcome.tables.map((t) => (
        <div key={t.id} className="text-foreground/80">
          {t.newName
            ? tr("backup.restoreDoneNew", { table: t.id, name: t.newName })
            : t.method === "structure"
              ? tr(madeEmpty(t) ? "backup.restoreDoneMade" : "backup.restoreDoneStructure", { table: t.id })
              : tr(docs ? "backup.restoreDoneDocs" : keys ? "backup.restoreDoneKeys" : "backup.restoreDoneTable", { table: t.id, updated: formatCount(t.updated), inserted: formatCount(t.inserted), deleted: formatCount(t.deleted) })}
          {(t.notices ?? []).filter((n) => t.newName || n.code !== "structureMade").map((n) => (
            <div key={n.code} className="text-[11.5px] text-warning">{noticeText(n)}</div>
          ))}
          <LostLines t={t} next={restoreNext(outcome, t)} />
        </div>
      ))}
      {(outcome.linked ?? []).length > 0 && <div className="text-foreground/80">{tr("backup.linkedDone", { tables: namesText(outcome.linked ?? [], 6) })}</div>}
      {onUndo && outcome.beforeId && (
        <div>
          <Button variant="secondary" size="sm" disabled={undoing} onClick={onUndo}>
            <Undo2 />
            {tr("backup.undoRestore")}
          </Button>
        </div>
      )}
    </div>
  );
}

/** The CREATE TRIGGER statement of a trigger that couldn't be created again,
 *  to create it by hand or with another account. */
function TriggerSql({ sql }: { sql: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <div className="mt-1 text-foreground">
      <div className="flex items-center gap-2">
        <span className="text-muted-foreground">{tr("backup.unfinishedTriggerSql")}</span>
        <Button
          size="sm"
          variant="ghost"
          className="h-6 px-2"
          onClick={() => {
            void writeText(sql)
              .catch(() => navigator.clipboard?.writeText(sql))
              .then(() => setCopied(true));
          }}
        >
          <Copy className="mr-1 size-3.5" />
          {copied ? tr("common.copied") : tr("backup.unfinishedCopySql")}
        </Button>
      </div>
      <pre className="selectable mt-1 max-h-32 overflow-auto whitespace-pre-wrap break-all rounded border border-border bg-background px-2 py-1 font-mono text-[11.5px]">{sql}</pre>
    </div>
  );
}

/** A MySQL swap the app stopped in the middle of, which the clean-up at start
 *  couldn't finish: which table, what is missing, and "check again". */
function UnfinishedBanner({ items, onRetry }: { items: Unfinished[]; onRetry: () => void }) {
  return (
    <Banner tone="error">
      <div className="space-y-1">
        {items.map((u) => (
          <div key={`${u.database}.${u.leftover}`}>
            <div className="font-medium">{tr("backup.unfinishedTitle", { table: u.database ? `${u.database}.${u.table}` : u.table })}</div>
            <ul className="list-disc pl-5">
              {unfinishedLines(u).map((line, i) => {
                const sql = u.elsewhere ? undefined : u.problems[i]?.sql;
                return (
                  <li key={line}>
                    {line}
                    {sql && <TriggerSql sql={sql} />}
                  </li>
                );
              })}
            </ul>
          </div>
        ))}
        <div className="flex items-center gap-3">
          <span className="text-muted-foreground">{unfinishedHint(items)}</span>
          <Button size="sm" variant="secondary" onClick={onRetry}>
            {tr("backup.unfinishedRetry")}
          </Button>
        </div>
      </div>
    </Banner>
  );
}
