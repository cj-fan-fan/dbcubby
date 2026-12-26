// New / edit a scheduled task: connection, what to do (backup, run a script, export a query),
// when (with the next five run times), and where the files go (folder, name template,
// retention). Production scripts go through the dangerous-statement check on save. Loaded
// with the 定时任务 panel.
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { FolderOpen, Loader2 } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";

import { FileField, Hint, Row, Segmented, Toggle, tildePath } from "@/components/connection/formBits";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { api, toDbError } from "@/lib/api";
import { type Action, type ExportFormat, type Schedule, scheduleApi, type Task } from "@/lib/schedule";
import { defaultTemplate, expectedExtension, startOfToday, withExtension } from "@/lib/scheduleText";
import { dangerFields, describeScriptDanger, scriptDangers } from "@/lib/scheduleScript";
import type { ConnectionConfig, DbKind, Favorite } from "@/lib/types";
import { cn, formatTime } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { tr } from "@/i18n";

const SQL_KINDS: DbKind[] = ["mysql", "postgres", "sqlite"];
const WEEK = [1, 2, 3, 4, 5, 6, 0];
const weekLabel = (d: number) => [tr("schedule.wdSun"), tr("schedule.wdMon"), tr("schedule.wdTue"), tr("schedule.wdWed"), tr("schedule.wdThu"), tr("schedule.wdFri"), tr("schedule.wdSat")][d];
const SELECT = "h-7 rounded-md border border-input-border bg-input px-2 text-[13px] outline-none focus-visible:ring-2 focus-visible:ring-ring/40";

/** Why a connection cannot run tasks (no saved password), or `null`. */
export function notSchedulable(cfg: ConnectionConfig): string | null {
  if (cfg.kind === "sqlite" || cfg.savePassword) return null;
  return tr("schedule.connectionDoesntHavePasswordSaved", { name: cfg.name });
}

function defaultDatabase(cfg: ConnectionConfig | undefined): string {
  if (!cfg) return "";
  if (cfg.kind === "sqlite") return "main";
  if (cfg.kind === "redis") return "0";
  return cfg.database ?? "";
}

export function defaultAction(kind: DbKind | undefined, type: Action["type"], database: string): Action {
  if (type === "script") return { type: "script", database: database || null, source: { type: "file", path: "" }, continueOnError: false, requireBackup: true, confirmedHash: null, dangers: [], dangerItems: [] };
  if (type === "export") return { type: "export", database: database || null, sql: "", format: "csv", gzip: false };
  if (kind === "redis") return { type: "backup", database: "", structureOnly: false, redisDb: Number(database) || 0, pattern: "", gzip: true };
  return { type: "backup", database, schema: kind === "postgres" ? "public" : null, tables: null, structureOnly: false, gzip: true };
}

/** A database name list from the open connection, if it is open (else typing is fine). */
function useNames(load: (() => Promise<string[]>) | null, deps: unknown[]) {
  const [names, setNames] = useState<string[] | null>(null);
  useEffect(() => {
    setNames(null);
    if (!load) return;
    let live = true;
    load().then(
      (n) => live && setNames(n),
      () => live && setNames(null),
    );
    return () => {
      live = false;
    };
    }, deps);
  return names;
}

export function TaskEditor({ initial, onClose, onSaved }: { initial: Task; onClose: () => void; onSaved: (t: Task) => void }) {
  const configs = useConnections((s) => s.configs);
  const status = useConnections((s) => s.status);
  const [task, setTask] = useState<Task>(initial);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const cfg = configs.find((c) => c.id === task.connId);
  const kind = cfg?.kind;
  const sql = !!kind && SQL_KINDS.includes(kind);
  const blocked = cfg ? notSchedulable(cfg) : null;
  const connected = !!cfg && status[cfg.id]?.state === "connected";
  const a = task.action;
  const set = (p: Partial<Task>) => setTask((t) => ({ ...t, ...p }));
  const setAction = (p: Partial<Action>) => setTask((t) => ({ ...t, action: { ...t.action, ...p } as Action }));

  // Template follows the action: a new extension when the format changes, the default when it was untouched.
  const replaceAction = (next: Action, c = cfg) => {
    setTask((t) => {
      const wasDefault = !t.output || t.output.template === defaultTemplate(c?.kind ?? kind, t.action);
      let template = t.output?.template ?? "";
      if (wasDefault || !template) template = defaultTemplate(c?.kind, next);
      else {
        const ext = expectedExtension(c?.kind, next);
        if (ext) template = withExtension(template, ext);
      }
      return { ...t, action: next, output: { dir: t.output?.dir ?? "", template, retention: t.output?.retention ?? { type: "count", n: 7 } } };
    });
  };

  const pickConn = (id: string) => {
    const c = configs.find((x) => x.id === id);
    const type = c && SQL_KINDS.includes(c.kind) ? a.type : "backup";
    setTask((t) => ({ ...t, connId: id }));
    replaceAction(defaultAction(c?.kind, type, defaultDatabase(c)), c);
  };

  const database = a.type === "backup" ? (kind === "redis" ? String(a.redisDb ?? 0) : a.database) : (a.database ?? "");
  const databases = useNames(connected && kind !== "redis" && kind !== "sqlite" ? () => api.listDatabases(task.connId) : null, [task.connId, connected]);
  const tables = useNames(
    connected && a.type === "backup" && a.database && kind !== "redis"
      ? kind === "mongodb"
        ? () => api.mongoListCollections(task.connId, a.database, false).then((l) => l.filter((c) => c.kind !== "view").map((c) => c.name))
        : () => api.listTables(task.connId, a.database, kind === "postgres" ? (a.schema ?? "public") : null).then((l) => l.filter((t) => t.kind === "table").map((t) => t.name))
      : null,
    [task.connId, connected, database, a.type === "backup" ? a.schema : null],
  );
  const [favorites, setFavorites] = useState<Favorite[]>([]);
  useEffect(() => {
    if (a.type === "script") api.favoritesList().then(setFavorites, () => {});
  }, [a.type]);
  const usableFavorites = favorites.filter((f) => f.kind === kind && (!f.connId || f.connId === task.connId));

  // Next five runs and the file name, from the backend (the same code that runs them).
  const [preview, setPreview] = useState<{ runs: number[]; error: string | null } | null>(null);
  const scheduleKey = JSON.stringify(task.schedule);
  useEffect(() => {
    const t = window.setTimeout(() => {
      scheduleApi.preview(task.schedule).then(setPreview, (e) => setPreview({ runs: [], error: toDbError(e).message }));
    }, 150);
    return () => window.clearTimeout(t);
    }, [scheduleKey]);
  const [fileName, setFileName] = useState<string | null>(null);
  const nameKey = JSON.stringify([task.output?.template, task.connId, a, task.name]);
  useEffect(() => {
    if (a.type === "script" || !task.output?.template) return setFileName(null);
    const t = window.setTimeout(() => {
      scheduleApi.namePreview(task).then(setFileName, (e) => setFileName(`⚠ ${toDbError(e).message}`));
    }, 200);
    return () => window.clearTimeout(t);
    }, [nameKey]);

  const save = async () => {
    if (!cfg) return setError(tr("schedule.chooseConnection"));
    if (blocked) return setError(blocked);
    let next = task;
    try {
      setSaving(true);
      setError(null);
      if (next.action.type === "script" && cfg.environment === "prod") {
        const info = await scheduleApi.script(next.action.source);
        const dangers = scriptDangers(info.text, cfg.kind);
        const where = next.action.database || cfg.database || cfg.name;
        const ok = await confirmAction({
          title: tr("schedule.runScriptProductionDatabaseSchedule"),
          message: dangers.length
            ? tr("schedule.scriptHasDangerousStatementsRun", { dangersCount: dangers.length, where })
            : tr("schedule.connectionMarkedProductionScriptRuns", { where, truncatedNote: info.truncated ? tr("schedule.scriptOver8MiBOnly") : "" }),
          detail: dangers.length ? dangers.map(describeScriptDanger).join("\n") : undefined,
          tone: "prod",
          confirmLabel: tr("schedule.saveTask"),
          typeToConfirm: dangers.length || info.truncated ? where : undefined,
          typeLabel: tr("users.typeDatabaseName"),
        });
        if (!ok) return;
        next = { ...next, action: { ...next.action, confirmedHash: info.hash, ...dangerFields(dangers) } };
      }
      const saved = await scheduleApi.save(next);
      onSaved(saved);
    } catch (e) {
      setError(toDbError(e).message);
    } finally {
      setSaving(false);
    }
  };

  const configsSorted = useMemo(() => [...configs].sort((x, y) => x.name.localeCompare(y.name)), [configs]);

  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="flex max-h-[88vh] max-w-[640px] flex-col" onOpenAutoFocus={(e) => e.preventDefault()}>
        <DialogHeader>
          <DialogTitle>{initial.id ? tr("schedule.editScheduledTask") : tr("schedule.newScheduledTask")}</DialogTitle>
          <DialogDescription>{tr("schedule.runsScheduleOnlyWhileApp")}</DialogDescription>
        </DialogHeader>
        <div className="grid min-h-0 grid-cols-[84px_minmax(0,1fr)] items-center gap-x-3 gap-y-3 overflow-auto px-5 pb-4 text-[13px]">
          <Row label={tr("common.name")}>
            <Input value={task.name} placeholder={tr("schedule.eGDailyOrdersBackup")} onChange={(e) => set({ name: e.target.value })} />
          </Row>
          <Row label={tr("common.connection")} top>
            <div className="flex flex-col gap-1.5">
              <select className={SELECT} value={task.connId} onChange={(e) => pickConn(e.target.value)}>
                {!cfg && <option value="">{tr("schemaDiff.chooseConnection")}</option>}
                {configsSorted.map((c) => (
                  <option key={c.id} value={c.id} disabled={!!notSchedulable(c)}>
                    {c.name}
                    {c.environment === "prod" ? tr("schemaDiff.production") : ""}
                    {notSchedulable(c) ? tr("schedule.passwordNotSaved") : ""}
                  </option>
                ))}
              </select>
              {blocked && <Hint tone="danger">{blocked}</Hint>}
            </div>
          </Row>
          <Row label={tr("schedule.action")}>
            <Segmented
              value={a.type}
              onChange={(type) => replaceAction(defaultAction(kind, type, database))}
              options={[
                { value: "backup", label: kind === "redis" ? tr("schedule.backupDUMP") : kind === "mongodb" ? tr("schedule.backupExportCollections") : tr("schedule.backupSQLDump") },
                ...(sql
                  ? ([
                      { value: "script", label: tr("schedule.runScript") },
                      { value: "export", label: tr("schedule.exportQuery") },
                    ] as const)
                  : []),
              ]}
            />
          </Row>

          {a.type === "backup" && kind === "redis" && (
            <>
              <Row label={tr("status.db")}>
                <div className="flex items-center gap-2">
                  <Input type="number" min={0} max={15} className="w-20" value={a.redisDb ?? 0} onChange={(e) => setAction({ redisDb: Math.max(0, Number(e.target.value) || 0) })} />
                  <span className="text-xs text-muted-foreground">{tr("schedule.keyPattern")}</span>
                  <Input className="font-mono text-xs" value={a.pattern ?? ""} placeholder={tr("schedule.allKeys")} onChange={(e) => setAction({ pattern: e.target.value })} />
                </div>
              </Row>
            </>
          )}
          {a.type === "backup" && kind !== "redis" && (
            <>
              <Row label={tr("library.database")}>
                <div className="flex items-center gap-2">
                  {kind === "sqlite" ? (
                    <span className="text-muted-foreground">{cfg?.filePath ? tildePath(cfg.filePath) : "main"}</span>
                  ) : (
                    <NameInput value={a.database} names={databases} placeholder={tr("schedule.databaseName")} onChange={(v) => setAction({ database: v, tables: null })} />
                  )}
                  {kind === "postgres" && (
                    <>
                      <span className="shrink-0 text-xs text-muted-foreground">{tr("common.schemaLabel")}</span>
                      <Input className="w-36" value={a.schema ?? "public"} onChange={(e) => setAction({ schema: e.target.value, tables: null })} />
                    </>
                  )}
                </div>
              </Row>
              {kind !== "mongodb" && (
                <Row label={tr("transfer.content")}>
                  <Segmented
                    value={a.structureOnly ? "structure" : "both"}
                    onChange={(v) => setAction({ structureOnly: v === "structure" })}
                    options={[
                      { value: "both", label: tr("transfer.structureData") },
                      { value: "structure", label: tr("transfer.structureOnly") },
                    ]}
                  />
                </Row>
              )}
              <Row label={tr("transfer.scope")} top>
                <TablePicker
                  what={kind === "mongodb" ? tr("status.collections") : tr("status.tables")}
                  all={kind === "mongodb" ? tr("schedule.allCollectionsDatabase") : kind === "postgres" ? tr("transfer.wholeSchema") : tr("schedule.wholeDatabase")}
                  some={kind === "mongodb" ? tr("schedule.chooseCollections") : tr("schedule.chooseTables")}
                  value={a.tables ?? null}
                  names={tables}
                  onChange={(tablesNext) => {
                    const next = { ...a, tables: tablesNext } as Action;
                    // MongoDB: {coll} is needed in the name unless it is one collection.
                    replaceAction(next);
                  }}
                />
              </Row>
            </>
          )}
          {a.type === "script" && (
            <>
              {kind !== "sqlite" && (
                <Row label={tr("library.database")}>
                  <NameInput value={a.database ?? ""} names={databases} placeholder={tr("schedule.connectionsDefaultDatabase")} onChange={(v) => setAction({ database: v || null })} />
                </Row>
              )}
              <Row label={tr("schedule.script")} top>
                <div className="flex flex-col gap-1.5">
                  <Segmented
                    value={a.source.type}
                    onChange={(t) => setAction({ source: t === "file" ? { type: "file", path: "" } : { type: "favorite", id: usableFavorites[0]?.id ?? "" }, confirmedHash: null })}
                    options={[
                      { value: "file", label: tr("schedule.sqlFile") },
                      { value: "favorite", label: tr("schedule.favoriteQuery") },
                    ]}
                  />
                  {a.source.type === "file" ? (
                    <FileField
                      value={a.source.path}
                      title={tr("schedule.chooseSqlFileRunSchedule")}
                      filters={[{ name: "SQL", extensions: ["sql"] }]}
                      onChange={(path) => setAction({ source: { type: "file", path: path ?? "" }, confirmedHash: null })}
                    />
                  ) : (
                    <select className={SELECT} value={a.source.id} onChange={(e) => setAction({ source: { type: "favorite", id: e.target.value }, confirmedHash: null })}>
                      {usableFavorites.length === 0 && <option value="">{tr("schedule.noFavoritesUsableConnection")}</option>}
                      {usableFavorites.map((f) => (
                        <option key={f.id} value={f.id}>
                          {f.folder ? `${f.folder} / ` : ""}
                          {f.name}
                        </option>
                      ))}
                    </select>
                  )}
                  <label className="flex w-fit items-center gap-2 text-[12.5px]">
                    <input type="checkbox" className="accent-primary" checked={a.continueOnError} onChange={(e) => setAction({ continueOnError: e.target.checked })} />
                    {tr("schedule.continueLaterStatementsAfterError")}</label>
                  <label className="flex w-fit items-center gap-2 text-[12.5px]">
                    <input type="checkbox" className="accent-primary" checked={a.requireBackup ?? false} onChange={(e) => setAction({ requireBackup: e.target.checked })} />
                    {tr("schedule.requireBackup")}</label>
                  <Hint>{tr("schedule.requireBackupHint")}</Hint>
                  {cfg?.environment === "prod" && (
                    <Hint tone="warning">{tr("schedule.productionConnectionDangerousStateme")}</Hint>
                  )}
                </div>
              </Row>
            </>
          )}
          {a.type === "export" && (
            <>
              {kind !== "sqlite" && (
                <Row label={tr("library.database")}>
                  <NameInput value={a.database ?? ""} names={databases} placeholder={tr("schedule.connectionsDefaultDatabase")} onChange={(v) => setAction({ database: v || null })} />
                </Row>
              )}
              <Row label={tr("mongo.query")} top>
                <textarea
                  className="h-24 w-full resize-y rounded-md border border-input-border bg-input px-2 py-1.5 font-mono text-xs outline-none focus-visible:ring-2 focus-visible:ring-ring/40"
                  value={a.sql}
                  spellCheck={false}
                  placeholder={tr("schedule.selectQueriesOnlyRunsAgain")}
                  onChange={(e) => setAction({ sql: e.target.value })}
                />
              </Row>
              <Row label={tr("transfer.format")}>
                <Segmented
                  value={a.format}
                  onChange={(format: ExportFormat) => replaceAction({ ...a, format })}
                  options={[
                    { value: "csv", label: "CSV" },
                    { value: "xlsx", label: "Excel" },
                    { value: "json", label: "JSON" },
                  ]}
                />
              </Row>
            </>
          )}

          <div className="col-span-2 mt-1 border-t border-border" />
          <Row label={tr("schedule.schedule")} top>
            <ScheduleEditor value={task.schedule} onChange={(schedule) => set({ schedule })} />
          </Row>
          <Row label={tr("schedule.nextRuns")} top>
            <div className="flex min-h-6 flex-col gap-0.5 pt-1 font-mono text-[12px] text-muted-foreground tabular-nums">
              {!preview ? (
                <Loader2 className="size-3.5 animate-spin" />
              ) : preview.error ? (
                <Hint tone="danger">{preview.error}</Hint>
              ) : (
                preview.runs.map((s) => <span key={s}>{formatRun(s)}</span>)
              )}
            </div>
          </Row>

          {a.type !== "script" && task.output && (
            <>
              <div className="col-span-2 mt-1 border-t border-border" />
              <OutputFields task={task} set={set} fileName={fileName} needsColl={kind === "mongodb" && a.type === "backup" && a.tables?.length !== 1} />
              <Row label={tr("schedule.compress")}>
                <label className="flex w-fit items-center gap-2 text-[12.5px]">
                  <Toggle checked={a.type === "backup" || a.type === "export" ? a.gzip : false} onChange={(gzip) => setAction({ gzip })} />
                  {tr("schedule.gzipAddsGzFileName")}</label>
              </Row>
            </>
          )}
          <Row label={tr("schedule.enabled")}>
            <Toggle checked={task.enabled} onChange={(enabled) => set({ enabled })} />
          </Row>
        </div>
        {error && <div className="selectable mx-5 mb-3 rounded-md bg-destructive/10 px-2.5 py-1.5 text-xs break-words text-destructive">{error}</div>}
        <DialogFooter>
          <Button variant="secondary" onClick={onClose}>
            {tr("tabs.cancel")}</Button>
          <Button disabled={saving || !cfg || !!blocked} onClick={() => void save()}>
            {saving && <Loader2 className="animate-spin" />}
            {tr("tabs.save")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function formatRun(s: number) {
  const d = new Date(s * 1000);
  return tr("schedule.timeOnWeekdays", { time: formatTime(s * 1000), WEEK_LABEL: weekLabel(d.getDay()) });
}

function NameInput({ value, names, placeholder, onChange }: { value: string; names: string[] | null; placeholder: string; onChange: (v: string) => void }) {
  const id = useMemo(() => `names-${Math.random().toString(36).slice(2)}`, []);
  return (
    <>
      <Input list={names ? id : undefined} value={value} placeholder={placeholder} onChange={(e) => onChange(e.target.value)} />
      {names && (
        <datalist id={id}>
          {names.map((n) => (
            <option key={n} value={n} />
          ))}
        </datalist>
      )}
    </>
  );
}

/** All, or some tables / collections: a checklist when the connection is open, else names typed with commas. */
function TablePicker({
  what,
  all,
  some,
  value,
  names,
  onChange,
}: {
  what: string;
  all: string;
  some: string;
  value: string[] | null;
  names: string[] | null;
  onChange: (v: string[] | null) => void;
}) {
  const [text, setText] = useState((value ?? []).join(", "));
  const checked = new Set(value ?? []);
  return (
    <div className="flex flex-col gap-1.5">
      <Segmented
        value={value ? "some" : "all"}
        onChange={(v) => onChange(v === "all" ? null : (value ?? names ?? []))}
        options={[
          { value: "all", label: all },
          { value: "some", label: some },
        ]}
      />
      {value &&
        (names ? (
          <div className="h-28 overflow-auto rounded-md border border-border bg-input py-1">
            {names.map((n) => (
              <label key={n} className="flex h-6 items-center gap-2 px-2 text-[12.5px] hover:bg-hover">
                <input
                  type="checkbox"
                  className="accent-primary"
                  checked={checked.has(n)}
                  onChange={(e) => onChange(e.target.checked ? [...value, n] : value.filter((x) => x !== n))}
                />
                <span className="truncate font-mono text-xs">{n}</span>
              </label>
            ))}
          </div>
        ) : (
          <Input
            className="font-mono text-xs"
            value={text}
            placeholder={tr("schedule.namesSeparatedCommasCheckThem", { what })}
            onChange={(e) => {
              setText(e.target.value);
              onChange(
                e.target.value
                  .split(",")
                  .map((s) => s.trim())
                  .filter(Boolean),
              );
            }}
          />
        ))}
      {value && value.length === 0 && <Hint tone="warning">{tr("schedule.noSelectedNothingExportedWhen", { what })}</Hint>}
    </div>
  );
}

type Kind = Schedule["type"];

function ScheduleEditor({ value, onChange }: { value: Schedule; onChange: (s: Schedule) => void }) {
  const hm = "hour" in value ? { hour: value.hour, minute: value.minute } : { hour: 3, minute: 0 };
  const switchTo = (k: Kind) => {
    if (k === value.type) return;
    if (k === "interval") onChange({ type: "interval", every: 1, unit: "hours", anchor: startOfToday() });
    else if (k === "daily") onChange({ type: "daily", ...hm });
    else if (k === "weekly") onChange({ type: "weekly", weekdays: [1, 2, 3, 4, 5], ...hm });
    else if (k === "monthly") onChange({ type: "monthly", days: [1], lastDay: false, ...hm });
    else onChange({ type: "cron", expr: `${hm.minute} ${hm.hour} * * *` });
  };
  const time = (
    <Input
      type="time"
      className="w-28"
      value={`${String(hm.hour).padStart(2, "0")}:${String(hm.minute).padStart(2, "0")}`}
      onChange={(e) => {
        const [h, m] = e.target.value.split(":").map(Number);
        if (Number.isFinite(h) && Number.isFinite(m)) onChange({ ...value, hour: h, minute: m } as Schedule);
      }}
    />
  );
  return (
    <div className="flex flex-col gap-2">
      <Segmented
        value={value.type}
        onChange={switchTo}
        options={[
          { value: "interval", label: tr("schedule.everyInterval") },
          { value: "daily", label: tr("schedule.dailyOption") },
          { value: "weekly", label: tr("schedule.weekly") },
          { value: "monthly", label: tr("schedule.monthlyOption") },
          { value: "cron", label: tr("schedule.cronAdvanced") },
        ]}
      />
      {value.type === "interval" && (
        <div className="flex items-center gap-2">
          {tr("schedule.everyWeekPrefix")}<Input type="number" min={1} className="w-20" value={value.every} onChange={(e) => onChange({ ...value, every: Math.max(1, Math.floor(Number(e.target.value) || 1)) })} />
          <select className={SELECT} value={value.unit} onChange={(e) => onChange({ ...value, unit: e.target.value as "minutes" | "hours" })}>
            <option value="minutes">{tr("schedule.minutes")}</option>
            <option value="hours">{tr("schedule.hours")}</option>
          </select>
          <span className="text-xs text-muted-foreground">{tr("schedule.counting0000Today")}</span>
        </div>
      )}
      {value.type === "daily" && <div className="flex items-center gap-2">{time}</div>}
      {value.type === "weekly" && (
        <div className="flex flex-wrap items-center gap-2">
          <div className="flex gap-1">
            {WEEK.map((d) => (
              <DayButton
                key={d}
                on={value.weekdays.includes(d)}
                onClick={() => onChange({ ...value, weekdays: value.weekdays.includes(d) ? value.weekdays.filter((x) => x !== d) : [...value.weekdays, d] })}
              >
                {weekLabel(d)}
              </DayButton>
            ))}
          </div>
          {time}
        </div>
      )}
      {value.type === "monthly" && (
        <div className="flex flex-col gap-2">
          <div className="grid w-fit grid-cols-8 gap-1">
            {Array.from({ length: 31 }, (_, i) => i + 1).map((d) => (
              <DayButton key={d} on={value.days.includes(d)} onClick={() => onChange({ ...value, days: value.days.includes(d) ? value.days.filter((x) => x !== d) : [...value.days, d] })}>
                {d}
              </DayButton>
            ))}
            <DayButton wide on={value.lastDay} onClick={() => onChange({ ...value, lastDay: !value.lastDay })}>
              {tr("schedule.lastDayOption")}</DayButton>
          </div>
          <div className="flex items-center gap-2">
            {time}
            <span className="text-xs text-muted-foreground">{tr("schedule.monthsWithout")}</span>
          </div>
        </div>
      )}
      {value.type === "cron" && (
        <div className="flex flex-col gap-1">
          <Input className="font-mono" value={value.expr} spellCheck={false} placeholder={tr("schedule.minHourDayMonthWeekday")} onChange={(e) => onChange({ ...value, expr: e.target.value })} />
          <span className="text-xs text-muted-foreground">{tr("schedule.n5FieldsMinuteHourDay")}</span>
        </div>
      )}
    </div>
  );
}

function DayButton({ on, wide, onClick, children }: { on: boolean; wide?: boolean; onClick: () => void; children: React.ReactNode }) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={cn(
        "h-6 rounded-md border text-[12px] tabular-nums",
        wide ? "col-span-2 px-2" : "w-7",
        on ? "border-primary bg-primary text-primary-foreground" : "border-input-border bg-input text-muted-foreground hover:text-foreground",
      )}
    >
      {children}
    </button>
  );
}

function OutputFields({ task, set, fileName, needsColl }: { task: Task; set: (p: Partial<Task>) => void; fileName: string | null; needsColl: boolean }) {
  const o = task.output!;
  const setOut = (p: Partial<NonNullable<Task["output"]>>) => set({ output: { ...o, ...p } });
  const choose = async () => {
    const dir = await openDialog({ directory: true, multiple: false, title: tr("schedule.chooseFolderSaveFiles"), defaultPath: o.dir || undefined });
    if (typeof dir === "string") setOut({ dir });
  };
  const r = o.retention;
  // Long paths: show the end (the folder's own name).
  const dirRef = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (dirRef.current) dirRef.current.scrollLeft = dirRef.current.scrollWidth;
  }, [o.dir]);
  return (
    <>
      <Row label={tr("library.folder")}>
        <div className="flex gap-1.5">
          <Input ref={dirRef} readOnly value={o.dir ? tildePath(o.dir) : ""} placeholder={tr("schedule.chooseFolder")} title={o.dir} className="font-mono text-xs" />
          <Button type="button" variant="secondary" className="shrink-0" onClick={() => void choose()}>
            <FolderOpen />
            {tr("conn.choose")}</Button>
        </div>
      </Row>
      <Row label={tr("schedule.fileName")} top>
        <div className="flex flex-col gap-1">
          <Input className="font-mono text-xs" value={o.template} spellCheck={false} onChange={(e) => setOut({ template: e.target.value })} />
          <span className="text-xs leading-relaxed text-muted-foreground">
            {tr("schedule.connectionNameDatabaseNameTask", { collNote: needsColl ? tr("schedule.collectionNameOneFilePer", { coll: "{coll}" }) : "", conn: "{conn}", db: "{db}", task: "{task}", yyyyMMdd_HHmm: "{yyyyMMdd_HHmm}" })}</span>
          {fileName && (
            <span className={cn("font-mono text-xs break-all", fileName.startsWith("⚠") ? "text-destructive" : "text-foreground")}>
              {fileName.startsWith("⚠") ? fileName : tr("schedule.eG", { fileName })}
            </span>
          )}
        </div>
      </Row>
      <Row label={tr("schedule.keep")} top>
        <div className="flex flex-col gap-1">
          <div className="flex items-center gap-2">
            <Segmented
              value={r.type}
              onChange={(t) => setOut({ retention: t === "all" ? { type: "all" } : { type: t, n: r.type === "all" ? (t === "count" ? 7 : 30) : r.n } })}
              options={[
                { value: "count", label: tr("schedule.latestCopies") },
                { value: "days", label: tr("schedule.latestDays") },
                { value: "all", label: tr("schedule.keepAll") },
              ]}
            />
            {r.type !== "all" && (
              <>
                <Input type="number" min={1} className="w-20" value={r.n} onChange={(e) => setOut({ retention: { type: r.type, n: Math.max(1, Math.floor(Number(e.target.value) || 1)) } })} />
                <span className="text-xs text-muted-foreground">{r.type === "count" ? tr("schedule.copies") : tr("settings.days")}</span>
              </>
            )}
          </div>
          {r.type !== "all" && <span className="text-xs text-muted-foreground">{tr("schedule.onlyOldFilesTaskCreated")}</span>}
        </div>
      </Row>
    </>
  );
}
