// 定时任务: every task with its schedule, next run and last result; on/off, run now, stop,
// edit, duplicate, delete; the selected task's run log (full errors, files in Finder).
// Production scripts whose file changed wait here for a new confirmation. Loaded the first
// time the tab opens (⌥⌘J, ⌘K, 工具 › 定时任务…).
import {
  AlertTriangle,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  CircleSlash,
  Copy,
  FolderOpen,
  Loader2,
  Pencil,
  Play,
  Plus,
  ShieldAlert,
  Square,
  Timer,
  Trash2,
  XCircle,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useState } from "react";

import { Toggle } from "@/components/connection/formBits";
import { shownKept } from "@/lib/notKept";
import { DbIcon } from "@/components/connection/DbIcon";
import { Button } from "@/components/ui/button";
import { useHoldAfterRun } from "@/hooks/useClickHold";
import { confirmAction } from "@/components/ui/confirm";
import { toDbError } from "@/lib/api";
import { type RunRecord, scheduleApi, type Task, type TaskDetail, type TaskView } from "@/lib/schedule";
import { actionLabel, describeSchedule, duplicateTask, newTask, runLine, STATUS_LABEL, TRIGGER_LABEL } from "@/lib/scheduleText";
import { dangerFields, describeScriptDanger, scriptDangers, shownDangers } from "@/lib/scheduleScript";
import { basename, cn, formatBytes, formatDuration, formatMs, formatTime } from "@/lib/utils";
import { WINDOWS } from "@/lib/platform";
import { tildePath } from "@/components/connection/formBits";
import { useConnections } from "@/stores/connections";
import { useSchedule } from "@/stores/schedule";
import { type SchedulesTab, useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";

import { notSchedulable, TaskEditor } from "./TaskEditor";
import { tr } from "@/i18n";

export default function SchedulesTabView({ tab, active }: { tab: SchedulesTab; active: boolean }) {
  const version = useSchedule((s) => s.version);
  const running = useSchedule((s) => s.running);
  const configs = useConnections((s) => s.configs);
  const patchTab = useTabs((s) => s.patchTab);
  const [list, setList] = useState<TaskView[] | null>(null);
  const [selected, setSelected] = useState<string | null>(tab.focus);
  const [detail, setDetail] = useState<TaskDetail | null>(null);
  const [editing, setEditing] = useState<Task | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(() => {
    scheduleApi.list().then(
      (l) => {
        setList(l);
        setSelected((s) => (s && l.some((t) => t.id === s) ? s : (l[0]?.id ?? null)));
      },
      (e) => setError(toDbError(e).message),
    );
  }, []);
  // Also on selecting a task: a script file changed outside the app shows up as 待确认.
  useEffect(() => {
    if (active) load();
  }, [active, version, selected, load]);
  useEffect(() => {
    if (tab.focus) setSelected(tab.focus);
  }, [tab.focus, tab.focusNonce]);
  useEffect(() => {
    if (!selected) return setDetail(null);
    let live = true;
    scheduleApi.detail(selected).then(
      (d) => live && setDetail(d),
      () => live && setDetail(null),
    );
    return () => {
      live = false;
    };
  }, [selected, version, active]);
  useEffect(() => {
    if (!list) return;
    const on = list.filter((t) => t.enabled).length;
    patchTab(tab.id, { status: { text: tr("schedule.tasks", { listCount: list.length, on }), tone: "muted" } });
  }, [list, tab.id, patchTab]);

  const act = async (f: () => Promise<unknown>) => {
    try {
      setError(null);
      await f();
    } catch (e) {
      setError(toDbError(e).message);
    }
    load();
  };

  const create = () => {
    const usable = configs.find((c) => !notSchedulable(c));
    const cfg = usable ?? configs[0];
    setEditing(newTask(cfg?.id ?? "", cfg?.kind ?? null, cfg?.kind === "sqlite" ? "main" : cfg?.kind === "redis" ? "0" : (cfg?.database ?? "")));
  };

  const remove = async (t: TaskView) => {
    const ok = await confirmAction({
      title: tr("schedule.deleteScheduledTask"),
      message: tr("schedule.deleteRunHistoryFilesAlready", { name: t.name }),
      tone: "danger",
      confirmLabel: tr("users.deleteVerb"),
    });
    if (ok) await act(() => scheduleApi.remove(t.id));
  };

  const reconfirm = async (t: TaskView) => {
    if (t.action.type !== "script" || !t.kind) return;
    try {
      const info = await scheduleApi.script(t.action.source);
      const dangers = scriptDangers(info.text, t.kind);
      const where = t.action.database || configs.find((c) => c.id === t.connId)?.database || t.connName || "";
      const ok = await confirmAction({
        title: tr("schedule.scriptChangedConfirmAgain"),
        message: tr("schedule.scriptDiffersWhenWasLast", { name: t.name, dangerNote: dangers.length ? tr("schedule.nowHasDangerousStatements", { dangersCount: dangers.length }) : "", where }),
        detail: dangers.length ? dangers.map(describeScriptDanger).join("\n") : info.text.slice(0, 2000) + (info.text.length > 2000 || info.truncated ? "\n…" : ""),
        tone: "prod",
        confirmLabel: tr("schedule.confirm"),
        typeToConfirm: dangers.length || info.truncated ? where : undefined,
        typeLabel: tr("users.typeDatabaseName"),
      });
      if (ok) await act(() => scheduleApi.reconfirm(t.id, info.hash, dangerFields(dangers)));
    } catch (e) {
      setError(toDbError(e).message);
    }
  };

  const runningIds = useMemo(() => new Set(running.map((r) => r.taskId)), [running]);
  const sel = list?.find((t) => t.id === selected) ?? null;

  return (
    <div className={cn("flex h-full min-h-0 flex-col bg-background", !active && "hidden")}>
      <div className="flex h-9 shrink-0 items-center gap-2 border-b border-border px-3">
        <Timer className="size-4 text-muted-foreground" />
        <span className="text-[13px] font-medium">{tr("layout.scheduledTasks")}</span>
        <span className="truncate text-xs text-muted-foreground">{tr("schedule.runOnlyWhileAppOpen")}</span>
        <div className="ml-auto flex items-center gap-1.5">
          <Button variant="ghost" size="sm" onClick={() => useUi.getState().openSettings("schedule")} title={tr("schedule.missedRunsFailureNotifications")}>
            {tr("palette.settings")}</Button>
          <Button size="sm" onClick={create} disabled={configs.length === 0}>
            <Plus />
            {tr("schedule.newTask")}</Button>
        </div>
      </div>
      {error && (
        <div className="selectable flex shrink-0 items-start gap-2 border-b border-border bg-destructive/10 px-3 py-1.5 text-[12.5px] text-destructive">
          <span className="min-w-0 flex-1 break-words">{error}</span>
          <button className="shrink-0 opacity-70 hover:opacity-100" onClick={() => setError(null)}>
            {tr("common.close")}</button>
        </div>
      )}
      {list && list.length === 0 ? (
        <div className="flex flex-1 flex-col items-center justify-center gap-3 px-8 text-center">
          <Timer className="size-8 text-muted-foreground/60" />
          <div className="text-[14px] font-medium">{tr("schedule.noScheduledTasksYet")}</div>
          <div className="max-w-[500px] text-[12.5px] leading-relaxed text-muted-foreground">
            {tr("schedule.backUpDatabasesScheduleSQL")}</div>
          <Button size="sm" onClick={create} disabled={configs.length === 0}>
            <Plus />
            {tr("schedule.newTask")}</Button>
        </div>
      ) : (
        <div className="flex min-h-0 flex-1">
          <div className="w-[46%] min-w-[340px] overflow-auto border-r border-border">
            {list?.map((t) => (
              <TaskRow
                key={t.id}
                t={t}
                running={runningIds.has(t.id)}
                selected={t.id === selected}
                onSelect={() => setSelected(t.id)}
                onToggle={(on) => void act(() => scheduleApi.setEnabled(t.id, on))}
              />
            ))}
          </div>
          <div className="min-w-0 flex-1 overflow-auto">
            {sel && (
              <TaskPane
                t={sel}
                detail={detail?.view.id === sel.id ? detail : null}
                running={runningIds.has(sel.id)}
                onRun={() => void act(() => scheduleApi.runNow(sel.id))}
                onStop={() => void act(() => scheduleApi.cancel(sel.id))}
                onEdit={() => setEditing(sel)}
                onDuplicate={() => setEditing(duplicateTask(sel, list?.map((x) => x.name) ?? []))}
                onDelete={() => void remove(sel)}
                onReconfirm={() => void reconfirm(sel)}
              />
            )}
          </div>
        </div>
      )}
      {editing && (
        <TaskEditor
          initial={editing}
          onClose={() => setEditing(null)}
          onSaved={(t) => {
            setEditing(null);
            setSelected(t.id);
            load();
          }}
        />
      )}
    </div>
  );
}

/** The last two folders of a path (`…/backups/orders`), `~` for the home folder. */
function shortDir(dir: string): string {
  const home = tildePath(dir);
  const sep = WINDOWS ? "\\" : "/";
  const parts = home.split(WINDOWS ? /[\\/]/ : "/").filter(Boolean);
  return parts.length <= 3 ? home : `…${sep}${parts.slice(-2).join(sep)}`;
}

function TaskRow({ t, running, selected, onSelect, onToggle }: { t: TaskView; running: boolean; selected: boolean; onSelect: () => void; onToggle: (on: boolean) => void }) {
  const last = t.last;
  return (
    <div
      role="button"
      tabIndex={0}
      onClick={onSelect}
      onKeyDown={(e) => e.key === "Enter" && onSelect()}
      className={cn("flex cursor-default items-start gap-2.5 border-b border-border px-3 py-2 text-[12.5px]", selected ? "bg-active" : "hover:bg-hover")}
    >
      <div className="pt-0.5" onClick={(e) => e.stopPropagation()}>
        <Toggle checked={t.enabled} onChange={onToggle} label={t.enabled ? tr("schedule.disable") : tr("schedule.enable")} />
      </div>
      <div className="min-w-0 flex-1">
        <div className="flex min-w-0 items-center gap-1.5">
          {t.kind && <DbIcon kind={t.kind} className="size-3.5 shrink-0" />}
          <span className={cn("truncate font-medium", !t.enabled && "text-muted-foreground")}>{t.name}</span>
          <Badges t={t} />
        </div>
        <div className="mt-0.5 truncate text-[11.5px] text-muted-foreground">
          {actionLabel(t.action, t.kind)} · {t.connName ?? tr("schemaDiff.connectionDeleted")} · {describeSchedule(t.schedule)}
        </div>
        <div className="mt-0.5 flex min-w-0 items-center gap-1.5 text-[11.5px] text-muted-foreground">
          {running ? (
            <span className="flex items-center gap-1 text-primary">
              <Loader2 className="size-3 animate-spin" />
              {tr("schedule.running")}</span>
          ) : last ? (
            <StatusIcon r={last} />
          ) : null}
          <span className="truncate">
            {last ? tr("schedule.last", { startedAt: formatTime(last.startedAt), STATUS_LABEL: STATUS_LABEL[last.status] }) : tr("schedule.neverRun")}
            {t.enabled && t.nextRun ? tr("schedule.next", { time: formatTime(t.nextRun * 1000) }) : t.enabled ? "" : tr("schedule.disabled")}
          </span>
        </div>
      </div>
    </div>
  );
}

function Badges({ t }: { t: TaskView }) {
  return (
    <>
      {t.prod && <span className="shrink-0 rounded-[3px] bg-prod px-1 text-[10px] leading-[14px] font-semibold text-white">{tr("schemaDiff.productionLabel")}</span>}
      {t.action.type === "script" && shownDangers(t.action).length > 0 && (
        <span className="flex shrink-0 items-center gap-0.5 rounded bg-destructive/10 px-1 text-[10.5px] text-destructive" title={shownDangers(t.action).join("\n")}>
          <ShieldAlert className="size-3" />
          {tr("schedule.dangerousStatements", { dangersCount: shownDangers(t.action).length })}</span>
      )}
      {t.needsConfirm && <span className="shrink-0 rounded bg-warning/15 px-1 text-[10.5px] text-warning">{tr("schedule.scriptChangedNeedsConfirming")}</span>}
      {t.problems.length > 0 && (
        <span className="shrink-0 text-warning" title={t.problems.join("\n")}>
          <AlertTriangle className="size-3.5" />
        </span>
      )}
    </>
  );
}

function StatusIcon({ r }: { r: RunRecord }) {
  if (r.status === "ok") return <CheckCircle2 className="size-3 shrink-0 text-success" />;
  if (r.status === "failed" || r.status === "blocked") return <XCircle className="size-3 shrink-0 text-destructive" />;
  return <CircleSlash className="size-3 shrink-0 text-muted-foreground" />;
}

function TaskPane(props: {
  t: TaskView;
  detail: TaskDetail | null;
  running: boolean;
  onRun: () => void;
  onStop: () => void;
  onEdit: () => void;
  onDuplicate: () => void;
  onDelete: () => void;
  onReconfirm: () => void;
}) {
  const { t, detail } = props;
  const o = t.output;
  // 立即运行 comes back where Stop was, as in the SQL editor (QueryTabView); not when another task is chosen.
  const runHold = useHoldAfterRun(props.running, { of: t.id });
  return (
    <div className="flex flex-col">
      <div className="flex flex-col gap-1.5 border-b border-border px-4 py-3">
        <div className="flex min-w-0 items-center gap-2">
          <span className="truncate text-[14px] font-semibold">{t.name}</span>
          <Badges t={t} />
        </div>
        <div className="text-[12px] text-muted-foreground">
          {actionLabel(t.action, t.kind)} · {t.connName ?? tr("schemaDiff.connectionDeleted")} · {describeSchedule(t.schedule)}
          {t.enabled && t.nextRun ? tr("schedule.next", { time: formatTime(t.nextRun * 1000) }) : ""}
        </div>
        {o && (
          <button className="flex w-fit max-w-full min-w-0 items-center gap-1 text-[12px] text-muted-foreground hover:text-foreground" title={tr("schedule.showFinder", { dir: o.dir })} onClick={() => void scheduleApi.reveal(o.dir)}>
            <FolderOpen className="size-3.5 shrink-0" />
            <span className="truncate font-mono text-[11.5px]">
              {shortDir(o.dir)}/{o.template}
            </span>
          </button>
        )}
        {t.problems.map((p) => (
          <div key={p} className="flex items-start gap-1 text-[12px] text-warning">
            <AlertTriangle className="mt-px size-3.5 shrink-0" />
            {p}
          </div>
        ))}
        {t.needsConfirm && (
          <div className="flex items-center gap-2 rounded-md bg-warning/10 px-2 py-1.5 text-[12px] text-warning">
            <AlertTriangle className="size-3.5 shrink-0" />
            <span className="min-w-0 flex-1">{tr("schedule.scriptProductionDatabaseChangedTask")}</span>
            <Button size="sm" variant="secondary" onClick={props.onReconfirm}>
              {tr("schedule.confirmAgain")}</Button>
          </div>
        )}
        <div className="mt-1 flex flex-wrap items-center gap-1.5">
          {props.running ? (
            <Button key="stop" size="sm" variant="secondary" onClick={props.onStop}>
              <Square className="fill-current" />
              {tr("tabs.stop")}</Button>
          ) : (
            <Button key="run" size="sm" onClick={props.onRun} hold={runHold} disabled={!t.connName || t.needsConfirm}>
              <Play />
              {tr("schedule.runNow")}</Button>
          )}
          <Button size="sm" variant="ghost" onClick={props.onEdit}>
            <Pencil />
            {tr("library.edit")}</Button>
          <Button size="sm" variant="ghost" onClick={props.onDuplicate}>
            <Copy />
            {tr("tabs.duplicate")}</Button>
          <Button size="sm" variant="ghost" onClick={props.onDelete} disabled={props.running}>
            <Trash2 />
            {tr("users.deleteVerb")}</Button>
        </div>
      </div>
      <div className="flex items-center gap-2 px-4 pt-3 pb-1 text-[12px] font-medium text-muted-foreground">
        {tr("schedule.runHistory")}{detail && <span className="font-normal">{tr("schedule.lastUp200Kept", { runsCount: detail.runs.length })}</span>}
      </div>
      {!detail ? (
        <div className="px-4 py-2">
          <Loader2 className="size-3.5 animate-spin text-muted-foreground" />
        </div>
      ) : detail.runs.length === 0 ? (
        <div className="px-4 py-2 text-[12.5px] text-muted-foreground">{tr("schedule.neverRunSentence")}</div>
      ) : (
        detail.runs.map((r, i) => <RunItem key={r.id} r={r} open={i === 0 && (r.status === "failed" || r.status === "blocked")} />)
      )}
    </div>
  );
}

function RunItem({ r, open: initiallyOpen }: { r: RunRecord; open: boolean }) {
  const [open, setOpen] = useState(initiallyOpen);
  const expandable = !!r.error || r.files.length > 0 || r.deleted.length > 0 || r.notes.length > 0;
  return (
    <div className="border-b border-border/60 px-4 py-1.5 text-[12.5px]">
      <button className="flex w-full min-w-0 items-center gap-2 text-left" onClick={() => expandable && setOpen((o) => !o)}>
        {expandable ? (
          open ? (
            <ChevronDown className="size-3.5 shrink-0 text-muted-foreground" />
          ) : (
            <ChevronRight className="size-3.5 shrink-0 text-muted-foreground" />
          )
        ) : (
          <span className="w-3.5 shrink-0" />
        )}
        <StatusIcon r={r} />
        <span className="shrink-0 font-mono text-[11.5px] text-muted-foreground tabular-nums">{formatTime(r.startedAt)}</span>
        <span className="shrink-0 rounded bg-muted px-1 text-[10.5px] text-muted-foreground">{TRIGGER_LABEL[r.trigger]}</span>
        <span className={cn("min-w-0 truncate", (r.status === "failed" || r.status === "blocked") && "text-destructive")}>{runLine(r, formatBytes)}</span>
        {r.elapsedMs > 0 && <span className="ml-auto shrink-0 text-[11.5px] text-muted-foreground tabular-nums">{r.elapsedMs < 60_000 ? formatMs(r.elapsedMs) : formatDuration(r.elapsedMs)}</span>}
      </button>
      {open && (
        <div className="mt-1 mb-1 ml-5 flex flex-col gap-1">
          <div className="text-[11.5px] text-muted-foreground">
            {tr("schedule.startedFinished", { startedAt: formatTime(r.startedAt), finishedAt: formatTime(r.finishedAt), scheduled: r.scheduledFor ? tr("schedule.scheduledFormattime", { time: formatTime(r.scheduledFor * 1000) }) : "" })}
          </div>
          {r.error && (
            <pre className="selectable max-h-60 overflow-auto rounded-md bg-destructive/10 px-2 py-1.5 font-mono text-[11.5px] whitespace-pre-wrap break-words text-destructive">
              {[shownKept(r.error.message), r.error.detail, r.error.hint].filter(Boolean).join("\n")}
            </pre>
          )}
          {r.notes.map((n) => (
            <div key={n} className="text-[11.5px] text-muted-foreground">
              {n}
            </div>
          ))}
          {r.files.map((f) => (
            <button key={f} className="flex w-fit min-w-0 items-center gap-1 text-[11.5px] text-primary hover:underline" title={tr("conn.showFinder")} onClick={() => void scheduleApi.reveal(f).catch(() => {})}>
              <FolderOpen className="size-3 shrink-0" />
              <span className="truncate font-mono">{basename(f)}</span>
            </button>
          ))}
          {r.deleted.length > 0 && (
            <div className="text-[11.5px] text-muted-foreground">
              {tr("schedule.deletedRetentionRule")}<span className="font-mono">{r.deleted.map(basename).join(tr("common.listSep"))}</span>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
