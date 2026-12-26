import { invoke } from "@/lib/invoke";
import { ArchiveRestore, Bell, Bot, ChevronDown, Sparkles, ChevronRight, History, KeyRound, Languages, Loader2, PencilLine, ShieldCheck, SquareTerminal, Timer, Trash2 } from "lucide-react";
import { lazy, Suspense, useCallback, useEffect, useState } from "react";

import { tildePath } from "@/components/connection/formBits";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { restoreTabsOn, setRestoreTabs } from "@/lib/openTabs";
import { api, toDbError } from "@/lib/api";
import { keepEditsOnSwitch } from "@/lib/commands";
import { notifyHistory } from "@/lib/historyBus";
import { describeNotifyTest, type NotifyTest } from "@/lib/notifyTest";
import type { KnownHostsFile, ListedKey, SettingsInfo } from "@/lib/types";
import { traceAfterPaint, traceMark } from "@/lib/trace";
import { cn, formatCount } from "@/lib/utils";
import { useNovice } from "@/stores/novice";
import { type SettingsSection, useUi } from "@/stores/ui";
import { useTabs } from "@/stores/tabs";
import { useUpdate } from "@/stores/update";
import type { UpdateView } from "@/lib/update";
import { switchBlockers } from "@/lib/switchGuard";
import { loadLang, locale, tr, useLang } from "@/i18n";

/** ⌘, : language, query history retention, table editing, scheduled tasks and trusted SSH hosts. */
// AI agents (1.7.0): loads the first time its section opens.
const AgentSettings = lazy(() => import("@/components/agent/AgentSettings"));
// AI helpers in the app (1.9.0): loads the first time its section opens.
const AiSettings = lazy(() => import("@/components/ai/AiSettings"));
// Backups (1.12.0): loads the first time its section opens.
const BackupSettings = lazy(() => import("@/components/backup/BackupSettings"));

export function SettingsDialog() {
  const section = useUi((s) => s.settings);
  const close = useUi((s) => s.closeSettings);
  const nav = (key: SettingsSection, label: string, Icon: typeof History) => (
    <button
      onClick={() => useUi.getState().openSettings(key)}
      className={cn(
        "flex h-7 items-center gap-2 rounded-md px-2 text-[13px]",
        section === key ? "bg-active text-foreground" : "text-muted-foreground hover:bg-hover hover:text-foreground",
      )}
    >
      <Icon className="size-4" />
      {label}
    </button>
  );
  return (
    <Dialog open={!!section} onOpenChange={(o) => !o && close()}>
      {section && (
        <DialogContent data-switch-ok className="flex h-[520px] max-h-[85vh] max-w-[720px] overflow-hidden p-0">
          <div className="flex w-44 shrink-0 flex-col gap-0.5 border-r border-border bg-sidebar p-2 pt-4">
            <DialogTitle className="px-2 pb-2 text-[13px]">{tr("tabs.settings")}</DialogTitle>
            <DialogDescription className="sr-only">{tr("settings.queryHistoryRunningStatementsTable")}</DialogDescription>
            {nav("general", tr("settings.general"), Languages)}
            {nav("history", tr("settings.history"), History)}
            {nav("query", tr("settings.running"), SquareTerminal)}
            {nav("editing", tr("settings.editingStructure"), PencilLine)}
            {nav("schedule", tr("layout.scheduledTasks"), Timer)}
            {nav("ai", "AI", Sparkles)}
            {nav("agent", tr("agent.aiAgentTitle"), Bot)}
            {nav("backup", tr("backup.settingsTitle"), ArchiveRestore)}
            {nav("hosts", tr("settings.trustedHosts"), ShieldCheck)}
          </div>
          {/* The key: every section starts at its top. */}
          <div key={section} className="min-w-0 flex-1 overflow-auto p-5 pr-10">
            {section === "general" ? (
              <GeneralSettings />
            ) : section === "history" ? (
              <HistorySettings />
            ) : section === "query" ? (
              <QuerySettings />
            ) : section === "editing" ? (
              <EditingSettings />
            ) : section === "schedule" ? (
              <ScheduleSettings />
            ) : section === "ai" ? (
              <Suspense fallback={<Loader2 className="size-4 animate-spin text-muted-foreground" />}>
                <AiSettings />
              </Suspense>
            ) : section === "backup" ? (
              <Suspense fallback={<Loader2 className="size-4 animate-spin text-muted-foreground" />}>
                <BackupSettings />
              </Suspense>
            ) : section === "agent" ? (
              <Suspense fallback={<Loader2 className="size-4 animate-spin text-muted-foreground" />}>
                <AgentSettings />
              </Suspense>
            ) : (
              <TrustedHosts />
            )}
          </div>
        </DialogContent>
      )}
    </Dialog>
  );
}

function HistorySettings() {
  const [info, setInfo] = useState<SettingsInfo | null>(null);
  const [entries, setEntries] = useState("");
  const [days, setDays] = useState("");
  const [message, setMessage] = useState<{ text: string; error?: boolean } | null>(null);
  const [busy, setBusy] = useState(false);

  const load = useCallback(async () => {
    try {
      const i = await api.settingsGet();
      setInfo(i);
      setEntries(String(i.settings.historyMaxEntries));
      setDays(String(i.settings.historyMaxDays));
    } catch (e) {
      setMessage({ text: toDbError(e).message, error: true });
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const parse = (v: string) => (/^\d{1,9}$/.test(v.trim()) ? Number(v.trim()) : null);
  const maxEntries = parse(entries);
  const maxDays = parse(days);
  const dirty =
    !!info && (maxEntries !== info.settings.historyMaxEntries || maxDays !== info.settings.historyMaxDays);
  const valid = maxEntries !== null && maxDays !== null;

  const save = async () => {
    if (!valid) return;
    setBusy(true);
    try {
      await api.settingsSave({ ...info!.settings, historyMaxEntries: maxEntries, historyMaxDays: maxDays });
      await load();
      setMessage({ text: tr("settings.savedOlderEntriesOverLimit") });
      notifyHistory();
    } catch (e) {
      setMessage({ text: toDbError(e).message, error: true });
    } finally {
      setBusy(false);
    }
  };

  const clear = async () => {
    const ok = await confirmAction({
      title: tr("settings.clearQueryHistory"),
      message: tr("settings.deleteAllHistoryEntriesFavorites", { historyCount: formatCount(info?.historyCount ?? 0) }),
      confirmLabel: tr("settings.clear"),
      tone: "danger",
    });
    if (!ok) return;
    setBusy(true);
    try {
      await api.historyClear();
      await load();
      setMessage({ text: tr("settings.queryHistoryCleared") });
      notifyHistory();
    } catch (e) {
      setMessage({ text: toDbError(e).message, error: true });
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex flex-col gap-5">
      <section>
        <h3 className="text-[13px] font-semibold">{tr("palette.queryHistory")}</h3>
        <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
          {tr("settings.everyStatementRunIncludingFailed")}</p>
        <form
          className="mt-3 grid w-fit grid-cols-[auto_96px_auto] items-center gap-x-2 gap-y-2 text-[13px]"
          onSubmit={(e) => {
            e.preventDefault();
            void save();
          }}
        >
          <span className="text-muted-foreground">{tr("settings.keepMost")}</span>
          <Input value={entries} inputMode="numeric" onChange={(e) => setEntries(e.target.value)} className="text-right tabular-nums" />
          <span>{tr("settings.entries")}</span>
          <span className="text-muted-foreground">{tr("settings.keepMost")}</span>
          <Input value={days} inputMode="numeric" onChange={(e) => setDays(e.target.value)} className="text-right tabular-nums" />
          <span>{tr("settings.days")}</span>
          <span />
          <span className="col-span-2 text-[11.5px] text-faint-foreground">{tr("settings.n0MeansNoLimit")}</span>
          <span />
          <div className="col-span-2">
            <Button type="submit" size="sm" disabled={!dirty || !valid || busy}>
              {tr("tabs.save")}</Button>
          </div>
        </form>
      </section>

      <section className="rounded-lg border border-border p-3">
        <div className="flex items-center gap-3">
          <div className="min-w-0 flex-1">
            <div className="text-[13px]">
              {tr("settings.entriesNow", { historyCount: info ? formatCount(info.historyCount) : "…" })}</div>
            {info && (
              <div className="selectable mt-0.5 truncate font-mono text-[11px] text-muted-foreground" title={info.dataDir}>
                {tildePath(info.dataDir)}/history.sqlite
              </div>
            )}
          </div>
          <Button variant="secondary" size="sm" onClick={() => void clear()} disabled={busy || !info?.historyCount}>
            <Trash2 />
            {tr("settings.clearHistory")}</Button>
        </div>
      </section>

      {message && <div className={cn("text-xs", message.error ? "text-destructive" : "text-success")}>{message.text}</div>}
    </div>
  );
}

type LangPref = "system" | "zh" | "en";

/** Switches the UI language: the backend and the native menu first, then this page. */
export async function switchLanguage(pref: LangPref) {
  // The switch re-mounts the UI: changes a view or dialog keeps itself would be lost.
  const blockers = switchBlockers();
  if (blockers.length) {
    const list = new Intl.ListFormat(locale(), { type: "conjunction" }).format(blockers);
    throw new Error(tr("settings.unsavedBeforeSwitch", { list }));
  }
  traceMark("language switch start");
  const lang = await api.setLanguage(pref);
  // A reload in this run keeps it (the language injected at launch is the old one).
  sessionStorage.setItem("dbc.lang", lang);
  await loadLang(lang);
  useTabs.getState().retitleTabs();
  traceAfterPaint("language switched");
}

function GeneralSettings() {
  useLang();
  const [pref, setPref] = useState<LangPref | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    api.settingsGet().then((i) => setPref(i.settings.language ?? "system"), (e) => setError(toDbError(e).message));
  }, []);
  const choose = async (next: LangPref) => {
    if (next === pref || busy) return;
    const before = pref;
    setPref(next);
    setBusy(true);
    try {
      await switchLanguage(next);
      setError(null);
    } catch (e) {
      setPref(before);
      setError(toDbError(e).message);
    } finally {
      setBusy(false);
    }
  };
  const options: { value: LangPref; label: string; hint?: string }[] = [
    { value: "system", label: tr("settings.followSystem"), hint: tr("settings.followSystemHint") },
    // Each language is named in itself, as macOS does in its language lists.
    { value: "zh", label: "中文" },
    { value: "en", label: "English" },
  ];
  return (
    <div className="flex flex-col gap-4">
      <section>
        <h3 className="text-[13px] font-semibold">{tr("settings.language")}</h3>
        <p className="mt-1 text-xs leading-relaxed text-muted-foreground">{tr("settings.languageIntro")}</p>
      </section>
      <div role="radiogroup" aria-label={tr("settings.language")} className="flex flex-col gap-2">
        {options.map((o) => (
          <label key={o.value} className="flex w-fit items-start gap-2.5 text-[13px]">
            <input
              type="radio"
              name="language"
              className="mt-0.5 accent-primary"
              checked={pref === o.value}
              disabled={pref === null || busy}
              onChange={() => void choose(o.value)}
            />
            <span>
              {o.label}
              {o.hint && <span className="mt-0.5 block text-xs text-muted-foreground">{o.hint}</span>}
            </span>
          </label>
        ))}
      </div>
      <p className="text-xs leading-relaxed text-muted-foreground">{tr("settings.languageRestartNote")}</p>
      {error && <div className="text-xs text-destructive">{error}</div>}
      <InterfaceSettings />
      <ReopenTabsSetting />
      <UpdateSetting />
    </div>
  );
}

/** 1.17.0: 重开时恢复标签页 (in app_prefs.json, not settings.json). Off deletes what was kept. */
function ReopenTabsSetting() {
  const [on, setOn] = useState<boolean | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    void restoreTabsOn().then(setOn);
  }, []);
  const change = async (next: boolean) => {
    setOn(next);
    try {
      await setRestoreTabs(next);
      setError(null);
    } catch (e) {
      setOn(!next);
      setError(toDbError(e).message);
    }
  };
  return (
    <>
      <section className="mt-2 border-t border-border pt-4">
        <h3 className="text-[13px] font-semibold">{tr("settings.reopenTabsTitle")}</h3>
      </section>
      <label className="flex w-fit items-start gap-2.5 text-[13px]">
        <input type="checkbox" data-testid="reopen-tabs" className="mt-0.5 accent-primary" checked={on ?? false} disabled={on === null} onChange={(e) => void change(e.target.checked)} />
        <span>
          {tr("settings.reopenTabs")}
          <span className="mt-0.5 block max-w-[460px] text-xs leading-relaxed text-muted-foreground">{tr("settings.reopenTabsHint")}</span>
        </span>
      </label>
      {error && <div className="text-xs text-destructive">{error}</div>}
    </>
  );
}

/** 1.18.0: whether to look for updates by itself (updates.json), and looking now. */
function UpdateSetting() {
  const view = useUpdate((s) => s.view);
  useEffect(() => void useUpdate.getState().reload(), []);
  if (!view) return null;
  return <UpdateSettingView view={view} />;
}

export function UpdateSettingView({ view }: { view: UpdateView }) {
  const u = useUpdate.getState();
  return (
    <>
      <section className="mt-2 border-t border-border pt-4">
        <h3 className="text-[13px] font-semibold">{tr("update.settingsTitle")}</h3>
      </section>
      {view.enabled ? (
        <label className="flex w-fit items-start gap-2.5 text-[13px]">
          <input type="checkbox" data-testid="update-auto" className="mt-0.5 accent-primary" checked={view.auto} onChange={(e) => void u.setAuto(e.target.checked)} />
          <span>
            {tr("update.auto")}
            <span className="mt-0.5 block max-w-[460px] text-xs leading-relaxed text-muted-foreground">{tr("update.autoHint")}</span>
          </span>
        </label>
      ) : (
        <p className="text-xs leading-relaxed text-muted-foreground">{tr("update.devBuild")}</p>
      )}
      <div className="flex items-center gap-3">
        <Button size="sm" variant="secondary" data-testid="update-check" onClick={() => void u.check()}>
          {tr("update.checkNow")}
        </Button>
        {view.enabled && (
          <span className="text-xs text-muted-foreground">
            {view.lastChecked ? tr("update.lastChecked", { time: new Date(view.lastChecked).toLocaleString(locale(), { dateStyle: "medium", timeStyle: "short" }) }) : tr("update.neverChecked")}
          </span>
        )}
      </div>
    </>
  );
}

/** 新手界面 (1.15.0): simple or full, and the beginner helps. Stored in novice.json. */
function InterfaceSettings() {
  const n = useNovice();
  const [error, setError] = useState<string | null>(null);
  const run = (p: Promise<void>) => p.then(() => setError(null), (e: unknown) => setError(toDbError(e).message));
  const check = (on: boolean, set: (v: boolean) => Promise<void>, label: string, hint: string, testId: string) => (
    <label className="flex w-fit items-start gap-2.5 text-[13px]">
      <input type="checkbox" data-testid={testId} className="mt-0.5 accent-primary" checked={on} disabled={!n.loaded} onChange={(e) => void run(set(e.target.checked))} />
      <span>
        {label}
        <span className="mt-0.5 block text-xs text-muted-foreground">{hint}</span>
      </span>
    </label>
  );
  return (
    <>
      <section className="mt-2 border-t border-border pt-4">
        <h3 className="text-[13px] font-semibold">{tr("settings.interface")}</h3>
        <p className="mt-1 text-xs leading-relaxed text-muted-foreground">{tr("settings.interfaceIntro")}</p>
      </section>
      <div role="radiogroup" aria-label={tr("settings.interface")} className="flex flex-col gap-2">
        {(
          [
            ["simple", tr("settings.interfaceSimple"), tr("settings.interfaceSimpleHint")],
            ["full", tr("settings.interfaceFull"), tr("settings.interfaceFullHint")],
          ] as const
        ).map(([value, label, hint]) => (
          <label key={value} className="flex w-fit items-start gap-2.5 text-[13px]">
            <input
              type="radio"
              name="interface"
              data-testid={`interface-${value}`}
              className="mt-0.5 accent-primary"
              checked={n.loaded && n.mode === value}
              disabled={!n.loaded}
              // Chosen here, not in the first-run question: novice.json records decidedBy "settings".
              onChange={() => {
                void run(n.setMode(value));
                keepEditsOnSwitch(value);
              }}
            />
            <span>
              {label}
              <span className="mt-0.5 block text-xs text-muted-foreground">{hint}</span>
            </span>
          </label>
        ))}
      </div>
      {check(n.glossary, (v) => n.setSwitch({ glossary: v }), tr("settings.glossaryTerms"), tr("settings.glossaryTermsHint"), "switch-glossary")}
      {n.mode === "full" && (
        <>
          {check(n.plainInFull, (v) => n.setSwitch({ plainInFull: v }), tr("settings.plainInFull"), tr("settings.plainInFullHint"), "switch-plain")}
          {check(
            n.confirmSummaryInFull,
            (v) => n.setSwitch({ confirmSummaryInFull: v }),
            tr("settings.confirmSummaryInFull"),
            tr("settings.confirmSummaryInFullHint"),
            "switch-confirm-summary",
          )}
        </>
      )}
      {error && <div className="text-xs text-destructive">{error}</div>}
    </>
  );
}

function EditingSettings() {
  const [info, setInfo] = useState<SettingsInfo | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    api.settingsGet().then(setInfo, (e) => setError(toDbError(e).message));
  }, []);

  const toggle = async (patch: Partial<SettingsInfo["settings"]>) => {
    if (!info) return;
    const settings = { ...info.settings, ...patch };
    setInfo({ ...info, settings });
    try {
      await api.settingsSave(settings);
      setError(null);
    } catch (e) {
      setInfo(info);
      setError(toDbError(e).message);
    }
  };

  return (
    <div className="flex flex-col gap-4">
      <section>
        <h3 className="text-[13px] font-semibold">{tr("settings.tableEditing")}</h3>
        <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
          {tr("settings.editsGridKeptPendingChanges")}</p>
      </section>
      <label className="flex w-fit items-start gap-2.5 text-[13px]">
        <input
          type="checkbox"
          className="mt-0.5 accent-primary"
          checked={info?.settings.previewBeforeSave ?? false}
          disabled={!info}
          onChange={(e) => void toggle({ previewBeforeSave: e.target.checked })}
        />
        <span>
          {tr("settings.previewSQLBeforeSavingCommands")}<span className="mt-0.5 block text-xs text-muted-foreground">
            {tr("settings.listsStatementsRunSavesAfter")}</span>
        </span>
      </label>
      <section>
        <h3 className="text-[13px] font-semibold">{tr("layout.schemaSnapshots")}</h3>
        <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
          {tr("settings.snapshotRecordsStructureOneMoment")}</p>
      </section>
      <label className="flex w-fit items-start gap-2.5 text-[13px]">
        <input
          type="checkbox"
          className="mt-0.5 accent-primary"
          checked={info?.settings.autoSnapshot ?? true}
          disabled={!info}
          onChange={(e) => void toggle({ autoSnapshot: e.target.checked })}
        />
        <span>
          {tr("settings.saveSnapshotBeforeStructureChanges")}<span className="mt-0.5 block text-xs text-muted-foreground">
            {tr("settings.beforeStructureSyncSavingTable")}</span>
        </span>
      </label>
      {error && <div className="text-xs text-destructive">{error}</div>}
    </div>
  );
}

const MISSED_CHOICES = [
  { value: "ask", get label() { return tr("settings.ask"); }, get hint() { return tr("settings.nextLaunchListsMissedTasks"); } },
  { value: "runOnce", get label() { return tr("settings.runOnceAutomatically"); }, get hint() { return tr("settings.howeverManyRunsWereMissed"); } },
  { value: "skip", get label() { return tr("settings.dontRun"); }, get hint() { return tr("settings.onlyRecordsHowManyRuns"); } },
] as const;

function ScheduleSettings() {
  const { info, error, toggle } = useToggleSettings();
  return (
    <div className="flex flex-col gap-4">
      <section>
        <h3 className="text-[13px] font-semibold">{tr("layout.scheduledTasks")}</h3>
        <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
          {tr("settings.scheduledTasksRunOnlyWhile")}</p>
      </section>
      <div className="flex flex-col gap-2">
        <span className="text-[13px]">{tr("settings.missedRunsDueWhileApp")}</span>
        {MISSED_CHOICES.map((c) => (
          <label key={c.value} className="flex w-fit items-start gap-2.5 text-[13px]">
            <input
              type="radio"
              name="schedule-missed"
              className="mt-0.5 accent-primary"
              checked={(info?.settings.scheduleMissed ?? "ask") === c.value}
              disabled={!info}
              onChange={() => void toggle({ scheduleMissed: c.value })}
            />
            <span>
              {c.label}
              <span className="mt-0.5 block text-xs text-muted-foreground">{c.hint}</span>
            </span>
          </label>
        ))}
      </div>
      <label className="flex w-fit items-start gap-2.5 text-[13px]">
        <input
          type="checkbox"
          className="mt-0.5 accent-primary"
          checked={info?.settings.scheduleNotify ?? true}
          disabled={!info}
          onChange={(e) => void toggle({ scheduleNotify: e.target.checked })}
        />
        <span>
          {tr("settings.sendNotificationWhenTaskFails")}<span className="mt-0.5 block text-xs text-muted-foreground">{tr("settings.macOSAsksPermissionFirstTime")}</span>
        </span>
      </label>
      <NotifyTestRow notifyOn={info?.settings.scheduleNotify ?? true} />
      {error && <div className="text-xs text-destructive">{error}</div>}
    </div>
  );
}

/** “发送测试通知”: lets the owner pick when macOS asks for permission, and checks it arrives. */
function NotifyTestRow({ notifyOn }: { notifyOn: boolean }) {
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<ReturnType<typeof describeNotifyTest> | null>(null);
  const run = async () => {
    setBusy(true);
    setResult(null);
    try {
      const t = await invoke<NotifyTest>("schedule_test_notification");
      setResult(describeNotifyTest(t, notifyOn));
    } catch (e) {
      setResult({ tone: "bad", text: tr("settings.notSent", { message: toDbError(e).message }), settings: false });
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="flex flex-col gap-1.5 pl-6">
      <div className="flex items-center gap-2">
        <Button size="sm" variant="secondary" disabled={busy} onClick={() => void run()}>
          {busy ? <Loader2 className="animate-spin" /> : <Bell />}
          {tr("settings.sendTestNotification")}</Button>
        {busy && <span className="text-xs text-muted-foreground">{tr("settings.ifMacOSAsksWhetherAllow")}</span>}
      </div>
      {result && (
        <div
          role="status"
          className={cn(
            "rounded-md border px-2.5 py-1.5 text-xs leading-relaxed",
            result.tone === "ok" && "border-success/40 bg-success/8 text-success",
            result.tone === "warn" && "border-warning/50 bg-warning/10 text-foreground",
            result.tone === "bad" && "border-destructive/40 bg-destructive/8 text-destructive",
          )}
        >
          {result.text}
          {result.settings && (
            <button
              className="ml-1.5 font-medium text-primary underline-offset-2 hover:underline"
              onClick={() => void invoke("open_notification_settings").catch(() => {})}
            >
              {tr("settings.openSystemSettingsNotifications")}</button>
          )}
        </div>
      )}
    </div>
  );
}

/** Checkbox settings saved as soon as they change. */
function useToggleSettings() {
  const [info, setInfo] = useState<SettingsInfo | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    api.settingsGet().then(setInfo, (e) => setError(toDbError(e).message));
  }, []);
  const toggle = async (patch: Partial<SettingsInfo["settings"]>) => {
    if (!info) return;
    const settings = { ...info.settings, ...patch };
    setInfo({ ...info, settings });
    try {
      await api.settingsSave(settings);
      setError(null);
    } catch (e) {
      setInfo(info);
      setError(toDbError(e).message);
    }
  };
  return { info, error, toggle };
}

function QuerySettings() {
  const { info, error, toggle } = useToggleSettings();
  return (
    <div className="flex flex-col gap-4">
      <section>
        <h3 className="text-[13px] font-semibold">{tr("settings.dangerousStatements")}</h3>
        <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
          {tr("settings.updateDELETEWithoutWHEREAlways")}</p>
      </section>
      <label className="flex w-fit items-start gap-2.5 text-[13px]">
        <input
          type="checkbox"
          className="mt-0.5 accent-primary"
          checked={info?.settings.confirmDangerousAll ?? false}
          disabled={!info}
          onChange={(e) => void toggle({ confirmDangerousAll: e.target.checked })}
        />
        <span>
          {tr("settings.confirmDangerousStatementsAllConnect")}<span className="mt-0.5 block text-xs text-muted-foreground">{tr("settings.sqlOnlyWhenOffOnly")}</span>
        </span>
      </label>
      <section>
        <h3 className="text-[13px] font-semibold">{tr("settings.placeholders")}</h3>
        <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
          {tr("settings.whenStatementHasNameName")}</p>
      </section>
      <label className="flex w-fit items-start gap-2.5 text-[13px]">
        <input
          type="checkbox"
          className="mt-0.5 accent-primary"
          checked={info?.settings.placeholders ?? true}
          disabled={!info}
          onChange={(e) => void toggle({ placeholders: e.target.checked })}
        />
        <span>
          {tr("settings.recognizePlaceholders")}<span className="mt-0.5 block text-xs text-muted-foreground">{tr("settings.whenOffStatementsSentWritten")}</span>
        </span>
      </label>
      {error && <div className="text-xs text-destructive">{error}</div>}
    </div>
  );
}

function TrustedHosts() {
  const [files, setFiles] = useState<KnownHostsFile[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  // The entry behind the current "host key changed" warning, marked in the list.
  const alert = useUi((s) => s.hostKeyAlert?.error.data) as
    | { file?: string; line?: number; fingerprint?: string; recordedFingerprint?: string }
    | undefined;
  const flagged = (f: KnownHostsFile, k: ListedKey) =>
    !!alert &&
    alert.file === f.path &&
    alert.line === k.line &&
    (alert.recordedFingerprint ?? alert.fingerprint) === k.fingerprint;

  const load = useCallback(async () => {
    try {
      setFiles(await api.knownHostsList());
      setError(null);
    } catch (e) {
      setError(toDbError(e).message);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const remove = async (k: ListedKey, f: KnownHostsFile) => {
    const ok = await confirmAction({
      title: tr("settings.deleteTrustedHost"),
      message: tr("settings.deleteHostKeyRecordNext", { host: k.hashed ? tr("settings.host") : k.hosts }),
      detail: `${k.keyType} ${k.fingerprint}`,
      confirmLabel: tr("sidebar.delete"),
      tone: "danger",
    });
    if (!ok) return;
    try {
      await api.knownHostsRemove(k.line, k.fingerprint);
      if (flagged(f, k)) useUi.getState().setHostKeyAlert(null);
      await load();
    } catch (e) {
      setError(toDbError(e).message);
      await load();
    }
  };

  return (
    <div className="flex flex-col gap-4">
      <section>
        <h3 className="text-[13px] font-semibold">{tr("settings.trustedHosts")}</h3>
        <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
          {tr("settings.serverHostKeysConfirmedWhen")}</p>
      </section>
      {error && <div className="text-xs text-destructive">{error}</div>}
      {!files && !error && <Loader2 className="size-4 animate-spin text-muted-foreground" />}
      {files?.map((f) => {
        const open = f.editable || expanded.has(f.path);
        return (
          <section key={f.path} className="flex flex-col gap-1.5">
            <button
              disabled={f.editable}
              onClick={() =>
                setExpanded((s) => {
                  const n = new Set(s);
                  if (n.has(f.path)) n.delete(f.path);
                  else n.add(f.path);
                  return n;
                })
              }
              className="flex items-center gap-1.5 text-left text-[12.5px] font-medium disabled:cursor-default"
            >
              {!f.editable && (open ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />)}
              <KeyRound className="size-3.5 text-muted-foreground" />
              {f.editable ? tr("settings.hostsRecordedDBClient") : tr("settings.hostsRecordedSystemSSHRead")}
              <span className="font-normal text-muted-foreground">{tr("settings.keysCountSuffix", { keysCount: f.keys.length })}</span>
            </button>
            <div className="selectable truncate font-mono text-[11px] text-faint-foreground" title={f.path}>
              {tildePath(f.path)}
            </div>
            {!f.editable && open && (
              <p className="text-[11.5px] leading-relaxed text-muted-foreground">
                {tr("settings.dbClientDoesntChangeFile")}
                <code className="selectable rounded bg-muted px-1 font-mono">{tr("settings.sshKeygenRHostname")}</code>
                {tr("settings.terminalPorts")}<code className="selectable rounded bg-muted px-1 font-mono">{tr("settings.hostnamePort")}</code>{tr("settings.closingParenStop")}</p>
            )}
            {open &&
              (f.keys.length === 0 ? (
                <div className="rounded-md border border-dashed border-border px-3 py-4 text-center text-xs text-faint-foreground">
                  {tr("settings.nothingRecordedYet")}</div>
              ) : (
                <div className="divide-y divide-border rounded-md border border-border">
                  {f.keys.map((k) => (
                    <div
                      key={`${k.line}:${k.fingerprint}`}
                      className={cn("flex items-center gap-3 px-3 py-2", flagged(f, k) && "bg-destructive/[0.06]")}
                    >
                      <div className="min-w-0 flex-1">
                        <div className="flex items-center gap-1.5 text-[12.5px]">
                          <span className={cn("truncate", k.hashed ? "text-muted-foreground italic" : "font-medium")}>
                            {k.hashed ? tr("settings.hostNameHashed") : k.hosts}
                          </span>
                          <span className="shrink-0 rounded bg-muted px-1 font-mono text-[10.5px] text-muted-foreground">
                            {k.keyType}
                          </span>
                          {k.revoked && (
                            <span className="shrink-0 rounded bg-destructive/10 px-1 text-[10.5px] text-destructive">{tr("settings.revoked")}</span>
                          )}
                          {flagged(f, k) && !k.revoked && (
                            <span className="shrink-0 rounded bg-destructive/10 px-1 text-[10.5px] text-destructive">
                              {tr("settings.doesntMatchWhatServerPresents")}</span>
                          )}
                        </div>
                        <div className="selectable truncate font-mono text-[11px] text-muted-foreground" title={k.fingerprint}>
                          {k.fingerprint}
                        </div>
                      </div>
                      {f.editable && (
                        <Button variant="ghost" size="sm" onClick={() => void remove(k, f)} className="shrink-0 text-destructive">
                          <Trash2 />
                          {tr("sidebar.delete")}</Button>
                      )}
                    </div>
                  ))}
                </div>
              ))}
          </section>
        );
      })}
    </div>
  );
}
