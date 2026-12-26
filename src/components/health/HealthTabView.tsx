// 数据库体检 (1.13.0): one tab per connection. Shows the last result (and when it ran) until
// 开始体检 is pressed; then each item's result as it comes in, with progress and 停止. Findings
// are grouped danger → suggestion, each with what can happen, how to fix it, the evidence,
// "Copy for Your AI", "Fix with SQL…" where SQL can fix it, and "I Know, Ignore". Items that
// weren't checked are listed apart with the reason, never counted as OK. Loaded on demand.
import { listen } from "@tauri-apps/api/event";
import { Check, ChevronDown, ChevronRight, CircleAlert, CircleCheck, CircleHelp, Copy, EyeOff, FileDown, History, Play, Square, Stethoscope, TriangleAlert, Wrench } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { DbIcon } from "@/components/connection/DbIcon";
import { Banner } from "@/components/schemaDiff/shared";
import { Button } from "@/components/ui/button";
import { useHoldAfterRun } from "@/hooks/useClickHold";
import { RelatedTerms } from "@/components/novice/Term";
import { tr } from "@/i18n";
import { api, toDbError } from "@/lib/api";
import { writeText } from "@/lib/clipboard";
import {
  type CheckResult,
  compare,
  EVENT_HEALTH,
  emptyRun,
  type Finding,
  findingKey,
  type FixPlan,
  groupByCheck,
  type HealthFile,
  healthApi,
  levelOf,
  mergeStep,
  pickBase,
  type ProgressEvent,
  type Run,
} from "@/lib/health";
import { aiText, checkCount, checkName, checkNotes, describe, lastRunText, markdown, notCheckedText, sentences, stepName } from "@/lib/healthText";
import { cn, formatTime } from "@/lib/utils";
import { saveDialog } from "@/lib/saveDialog";
import { movedFrom } from "@/lib/place";
import { useConnections } from "@/stores/connections";
import { type HealthTab, useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";

import { FixDialog } from "./FixDialog";

/** Checks SQL can fix (the backend decides the statements). */
const FIXABLE = new Set(["rls_disabled", "rls_bypass_view", "rls_bypass_function", "fk_without_index", "no_primary_key"]);

export default function HealthTabView({ tab, active }: { tab: HealthTab; active: boolean }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const databases = useConnections((s) => s.databases[tab.connId]);
  const patchTab = useTabs((s) => s.patchTab);
  const [file, setFile] = useState<HealthFile | null>(null);
  const [project, setProject] = useState(false);
  const [live, setLive] = useState<Run | null>(null);
  const [job, setJob] = useState<string | null>(null);
  const [progress, setProgress] = useState<ProgressState | null>(null);
  const [stopping, setStopping] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [database, setDatabase] = useState<string | null>(null);
  const [fixing, setFixing] = useState<Finding | null>(null);
  const [fixedOnce, setFixedOnce] = useState(false);
  const jobRef = useRef<string | null>(null);
  jobRef.current = job;

  const load = useCallback(() => {
    healthApi.load(tab.connId).then(
      (v) => {
        setFile(v.file);
        setProject(v.project);
        if (v.running && !jobRef.current) setJob(v.running);
      },
      (e) => setError(toDbError(e).message),
    );
  }, [tab.connId]);

  useEffect(() => {
    if (active) load();
  }, [active, load]);

  // Progress of this connection's run: one step at a time, then the stored result.
  useEffect(() => {
    const un = listen<ProgressEvent>(EVENT_HEALTH, (e) => {
      const p = e.payload;
      if (p.connId !== tab.connId) return;
      if ("progress" in p) {
        setProgress({ index: p.progress.index + 1, total: p.progress.total, step: p.progress.step, part: p.progress.part });
        if (!p.progress.starting) setLive((r) => mergeStep(r ?? emptyRun(cfg?.kind ?? null, database), p.progress.out));
        return;
      }
      setJob(null);
      setProgress(null);
      setStopping(false);
      if (p.error) setError(tr("health.runFailed", { error: p.error.message }));
      if (p.saveError) setError(tr("health.saveFailed", { error: p.saveError.message }));
      if (p.run) setLive(p.run);
      load();
    });
    return () => {
      void un.then((f) => f());
    };
  }, [tab.connId, cfg?.kind, database, load]);

  useEffect(() => {
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(null), 4000);
    return () => window.clearTimeout(t);
  }, [notice]);

  const running = job !== null;
  // 重新体检 comes back where Stop was: a second click meant for Stop doesn't start it again.
  const startHold = useHoldAfterRun(running);
  // While running: what came in so far. Afterwards: the stored last run (or the live one when saving failed).
  const run = running ? live : (file?.last ?? live);
  // Measured against the latest complete run of the same database before the one shown.
  const base = run ? pickBase(run, file) : null;
  const shown = useMemo(() => (run ? compare(run, base, file) : null), [run, base, file]);

  useEffect(() => {
    patchTab(tab.id, {
      busy: running,
      status: shown ? { text: [tr("health.countDanger", { count: shown.counts.danger }), tr("health.countWarn", { count: shown.counts.warn }), tr("health.countNotChecked", { count: shown.counts.notChecked })].join(" · "), tone: shown.counts.danger ? "error" : "muted" } : null,
    });
  }, [shown, running, tab.id, patchTab]);

  const start = async () => {
    setError(null);
    setNotice(null);
    setFixedOnce(false);
    setLive(emptyRun(cfg?.kind ?? null, database));
    try {
      const id = await healthApi.start(tab.connId, database);
      setJob(id);
    } catch (e) {
      setLive(null);
      setError(tr("health.runFailed", { error: toDbError(e).message }));
    }
  };

  const stop = () => {
    setStopping(true);
    void healthApi.cancel(tab.connId);
  };

  const setIgnored = async (f: Finding, ignore: boolean) => {
    try {
      setFile(await healthApi.ignore(tab.connId, f.check, f.target, ignore));
    } catch (e) {
      setError(toDbError(e).message);
    }
  };

  const plansFor = async (items: Finding[]): Promise<Map<string, FixPlan>> => {
    const plans = new Map<string, FixPlan>();
    for (const f of items) {
      if (!FIXABLE.has(f.check)) continue;
      const p = await healthApi.fix(tab.connId, f).catch(() => null);
      if (p) plans.set(findingKey(f.check, f.target), p);
    }
    return plans;
  };

  // What was found is of another place: its fixes aren't offered until it is checked again.
  const now = useConnections((s) => s.places[tab.connId]);
  const moved = !!run?.place && movedFrom(run.place, now, true);

  const copyForAi = async (f: Finding) => {
    if (!run) return;
    const plan = FIXABLE.has(f.check) ? await healthApi.fix(tab.connId, f).catch(() => null) : null;
    await writeText(aiText(f, run, plan));
    setNotice(tr("health.copied"));
  };

  const exportMd = async () => {
    if (!run || !shown || !cfg) return;
    const path = await saveDialog({
      title: tr("health.exportMarkdown"),
      defaultPath: `${tr("health.exportFileName", { name: cfg.name.replace(/[/\\:*?"<>|]+/g, "-") })}.md`,
      filters: [{ name: "Markdown", extensions: ["md"] }],
    });
    if (!path) return;
    try {
      const plans = await plansFor([...shown.findings, ...shown.ignored]);
      await api.explainSave(path, markdown(cfg.name, run, shown, plans, (f) => findingKey(f.check, f.target)));
      setNotice(tr("health.exported", { path }));
    } catch (e) {
      setError(toDbError(e).message);
    }
  };

  const kind = cfg?.kind ?? null;
  const dbChoices = kind === "postgres" || kind === "mysql" || kind === "mongodb" ? (databases ?? []) : [];

  return (
    <div className={cn("flex h-full min-h-0 flex-col bg-background", !active && "hidden")}>
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border px-3 py-2">
        {cfg && <DbIcon kind={cfg.kind} className="size-3.5" />}
        <span className="text-[13px] font-medium">{cfg?.name}</span>
        {dbChoices.length > 1 && (
          <label className="ml-2 flex items-center gap-1 text-[12px] text-muted-foreground">
            {tr("health.database")}
            <select
              className="rounded-md border border-border bg-background px-1.5 py-0.5 text-[12px] text-foreground"
              value={database ?? useConnections.getState().defaultDatabase(tab.connId) ?? ""}
              disabled={running}
              onChange={(e) => setDatabase(e.target.value || null)}
            >
              {dbChoices.map((d) => (
                <option key={d} value={d}>
                  {d}
                </option>
              ))}
            </select>
          </label>
        )}
        <div className="ml-auto flex items-center gap-1.5">
          {run && !running && shown && (
            <Button variant="ghost" size="sm" onClick={() => void exportMd()}>
              <FileDown />
              {tr("health.exportMarkdown")}
            </Button>
          )}
          {running ? (
            <Button key="stop" variant="secondary" size="sm" disabled={stopping} onClick={stop}>
              <Square />
              {stopping ? tr("health.stopping") : tr("health.stop")}
            </Button>
          ) : (
            <Button key="start" size="sm" hold={startHold} onClick={() => void start()}>
              <Play />
              {file?.last ? tr("health.again") : tr("health.start")}
            </Button>
          )}
        </div>
      </div>
      {error && (
        <Banner tone="error" onClose={() => setError(null)}>
          {error}
        </Banner>
      )}
      {notice && <Banner tone="success">{notice}</Banner>}
      {moved && !running && (
        <Banner tone="warning">{tr("health.movedRun", { from: run?.place?.label ?? "", to: now?.label ?? "" })}</Banner>
      )}
      {fixedOnce && !running && <Banner tone="muted">{tr("health.afterFix")}</Banner>}
      <div className="min-h-0 flex-1 overflow-auto">
        <div className="mx-auto max-w-4xl px-4 py-3">
          {running && progress && <ProgressBox progress={progress} kind={cfg?.kind ?? null} />}
          {!run && (
            <div className="space-y-2 py-6 text-[13px] text-muted-foreground">
              <p>{tr("health.intro")}</p>
              {project && <p>{tr("health.introProject")}</p>}
              {file && !file.last && <p>{tr("health.neverRun")}</p>}
              <RelatedTerms ids={["primaryKey", "index", "foreignKey", "sensitive", "rls"]} />
            </div>
          )}
          {run && shown && (
            <>
              {!running && (
                <div className="mb-2 text-[12px] text-muted-foreground">
                  {lastRunText(run, Date.now())}
                </div>
              )}
              <Summary counts={shown.counts} />
              {shown.findings.length === 0 && !running && <p className="my-3 text-[13px]">{tr("health.noFindings")}</p>}
              <div className="mt-3 space-y-3">
                {groupByCheck(shown.findings).map((g, gi) => (
                  <FindingGroup key={g.check} items={g.items} check={run.checks.find((c) => c.check === g.check)} first={gi === 0}>
                    {(f, i) => (
                      <FindingCard
                        key={findingKey(f.check, f.target)}
                        f={f}
                        run={run}
                        fresh={shown.fresh.has(findingKey(f.check, f.target))}
                        canFix={!running && !moved && FIXABLE.has(f.check)}
                        onCopy={() => void copyForAi(f)}
                        onFix={() => setFixing(f)}
                        onIgnore={() => void setIgnored(f, true)}
                        connId={tab.connId}
                        // With many findings only the first few dangers start open.
                        defaultOpen={levelOf(f) === "danger" && gi === 0 && i < OPEN_FIRST}
                      />
                    )}
                  </FindingGroup>
                ))}
              </div>
              {shown.notChecked.length > 0 && <NotCheckedList items={shown.notChecked} />}
              {shown.stale.length > 0 && shown.staleAt !== null && !running && (
                <StaleList at={shown.staleAt}>
                  {groupByCheck(shown.stale).map((g) => (
                    <FindingGroup key={g.check} items={g.items} check={undefined} first={false}>
                      {(f) => (
                        <FindingCard
                          key={findingKey(f.check, f.target)}
                          f={f}
                          run={run}
                          fresh={false}
                          canFix={false}
                          onCopy={() => void copyForAi(f)}
                          onFix={() => {}}
                          onIgnore={() => void setIgnored(f, true)}
                          connId={tab.connId}
                          defaultOpen={false}
                        />
                      )}
                    </FindingGroup>
                  ))}
                </StaleList>
              )}
              {shown.ok.length > 0 && <OkList items={shown.ok} />}
              {shown.fixed.length > 0 && !running && (
                <Section title={tr("health.fixedHeading", { count: shown.fixed.length })} icon={<Check className="size-3.5 text-success" />}>
                  {shown.fixed.map((f) => (
                    <div key={findingKey(f.check, f.target)} className="text-[12.5px] text-muted-foreground line-through decoration-muted-foreground/40">
                      {describe(f, { kind: run.kind }).title}
                    </div>
                  ))}
                </Section>
              )}
              {shown.ignored.length > 0 && (
                <Section title={tr("health.ignoredHeading", { count: shown.ignored.length })} icon={<EyeOff className="size-3.5 text-muted-foreground" />}>
                  {shown.ignored.map((f) => (
                    <div key={findingKey(f.check, f.target)} className="flex items-center gap-2 text-[12.5px] text-muted-foreground">
                      <span className="min-w-0 flex-1 truncate">{describe(f, { kind: run.kind }).title}</span>
                      <Button variant="ghost" size="sm" onClick={() => void setIgnored(f, false)}>
                        {tr("health.unignore")}
                      </Button>
                    </div>
                  ))}
                </Section>
              )}
            </>
          )}
        </div>
      </div>
      {fixing && run && cfg && (
        <FixDialog
          finding={fixing}
          run={run}
          connId={tab.connId}
          prod={cfg.environment === "prod"}
          onClose={(ran) => {
            setFixing(null);
            if (ran) setFixedOnce(true);
          }}
        />
      )}
    </div>
  );
}

interface ProgressState {
  index: number;
  total: number;
  step: string;
  part?: [number, number];
}

/** Findings shown per check before "N more, show"; and how many dangers start open. */
export const GROUP_FIRST = 5;
const OPEN_FIRST = 3;

export function ProgressBox({ progress, kind }: { progress: ProgressState; kind: string | null }) {
  const part = progress.part;
  // Inside a long step the bar moves with the tables done, not only between steps.
  const within = part && part[1] > 0 ? part[0] / part[1] : 0;
  const pct = Math.round(((progress.index - 1 + within) / Math.max(progress.total, 1)) * 100);
  return (
    <div className="mb-3 rounded-lg border border-border bg-muted/40 px-3 py-2 text-[12.5px]">
      <div className="mb-1.5 flex items-center gap-2">
        <Stethoscope className="size-3.5 text-muted-foreground" />
        {tr("health.progress", { index: progress.index, total: progress.total, step: stepName(progress.step) })}
        {part && <span className="text-muted-foreground">{tr(kind === "mongodb" ? "health.progressPartFields" : "health.progressPart", { done: part[0], of: part[1] })}</span>}
      </div>
      <div className="h-1 overflow-hidden rounded bg-border">
        <div className="h-full bg-primary transition-[width]" style={{ width: `${Math.max(0, Math.min(100, pct))}%` }} />
      </div>
    </div>
  );
}

/** One check's findings: name, count (with the ones not listed) and its notes; the first few, the rest folded. */
export function FindingGroup({
  items,
  check,
  first,
  children,
  defaultExpanded = false,
}: {
  items: Finding[];
  check: CheckResult | undefined;
  first: boolean;
  children: (f: Finding, i: number) => React.ReactNode;
  defaultExpanded?: boolean;
}) {
  const [expanded, setExpanded] = useState(defaultExpanded);
  const head = items[0];
  if (!head) return null;
  const count = items.length + (check?.more ?? 0);
  // The count on its own as a label, the other notes as sentences after it.
  const countLabel = check ? checkCount(check, true) : null;
  const notes = check ? checkNotes(check, false) : [];
  const shownItems = expanded ? items : items.slice(0, GROUP_FIRST);
  const hidden = items.length - shownItems.length;
  return (
    <div className={cn(!first && "pt-1")}>
      <div className="mb-1 flex flex-wrap items-baseline gap-x-2 text-[12.5px]">
        <span className="font-medium">{tr("health.groupHeading", { name: checkName(head.check), count })}</span>
        {countLabel && <span className="text-[12px] text-muted-foreground">{countLabel}</span>}
        {notes.length > 0 && <span className="text-[12px] text-muted-foreground">{sentences(notes)}</span>}
      </div>
      <div className="space-y-2">{shownItems.map((f, i) => children(f, i))}</div>
      {hidden > 0 && (
        <Button variant="ghost" size="sm" className="mt-1" onClick={() => setExpanded(true)}>
          <ChevronDown />
          {tr("health.groupMore", { count: hidden })}
        </Button>
      )}
    </div>
  );
}

/** Items not checked this time: what the last complete check found there, marked as last time's. */
export function StaleList({ at, children }: { at: number; children: React.ReactNode }) {
  return (
    <div className="mt-4 rounded-lg border border-dashed border-border px-3 py-2">
      <div className="mb-1 flex items-center gap-1.5 text-[12.5px] font-medium">
        <History className="size-3.5 text-muted-foreground" />
        {tr("health.staleHeading", { when: formatTime(at) })}
      </div>
      <p className="mb-2 text-[12px] text-muted-foreground">{tr("health.staleNote")}</p>
      <div className="space-y-3">{children}</div>
    </div>
  );
}

export function Summary({ counts }: { counts: { danger: number; warn: number; ok: number; notChecked: number } }) {
  const item = (icon: React.ReactNode, text: string, cls: string) => (
    <span className={cn("inline-flex items-center gap-1 rounded-md border border-border px-2 py-0.5 text-[12px]", cls)}>
      {icon}
      {text}
    </span>
  );
  return (
    <div className="flex flex-wrap gap-1.5">
      {item(<CircleAlert className="size-3.5" />, tr("health.countDanger", { count: counts.danger }), counts.danger ? "text-destructive border-destructive/40 bg-destructive/5" : "text-muted-foreground")}
      {item(<TriangleAlert className="size-3.5" />, tr("health.countWarn", { count: counts.warn }), counts.warn ? "text-warning border-warning/40 bg-warning/5" : "text-muted-foreground")}
      {item(<CircleCheck className="size-3.5" />, tr("health.countOk", { count: counts.ok }), "text-success")}
      {item(<CircleHelp className="size-3.5" />, tr("health.countNotChecked", { count: counts.notChecked }), "text-muted-foreground")}
    </div>
  );
}

export function FindingCard({
  f,
  run,
  fresh,
  canFix,
  onCopy,
  onFix,
  onIgnore,
  connId,
  defaultOpen,
}: {
  f: Finding;
  run: Run;
  fresh: boolean;
  canFix: boolean;
  onCopy: () => void;
  onFix: () => void;
  onIgnore: () => void;
  connId: string;
  defaultOpen?: boolean;
}) {
  const [open, setOpen] = useState(defaultOpen ?? levelOf(f) === "danger");
  const d = describe(f, { kind: run.kind });
  const danger = levelOf(f) === "danger";
  return (
    <div className={cn("rounded-lg border bg-background", danger ? "border-destructive/40" : "border-warning/40")}>
      <button className="flex w-full items-start gap-2 px-3 py-2 text-left" onClick={() => setOpen((o) => !o)} aria-expanded={open}>
        {open ? <ChevronDown className="mt-0.5 size-3.5 shrink-0 text-muted-foreground" /> : <ChevronRight className="mt-0.5 size-3.5 shrink-0 text-muted-foreground" />}
        <span className={cn("mt-px shrink-0 rounded px-1.5 py-px text-[11px] font-medium", danger ? "bg-destructive/15 text-destructive" : "bg-warning/15 text-warning")}>
          {danger ? tr("health.levelDanger") : tr("health.levelWarn")}
        </span>
        <span className="selectable min-w-0 flex-1 text-[13px] font-medium">{d.title}</span>
        {fresh && <span className="shrink-0 rounded bg-primary/15 px-1.5 py-px text-[11px] text-primary">{tr("health.newBadge")}</span>}
      </button>
      {open && (
        <div className="selectable space-y-2 border-t border-border/60 px-3 py-2 pl-9 text-[12.5px]">
          {d.consequence.length > 0 && (
            <div>
              <div className="text-[11.5px] font-medium text-muted-foreground">{tr("health.consequenceLabel")}</div>
              <p>{sentences(d.consequence)}</p>
            </div>
          )}
          {d.fix.length > 0 && (
            <div>
              <div className="text-[11.5px] font-medium text-muted-foreground">{tr("health.fixLabel")}</div>
              {d.fix.map((x) => (
                <p key={x}>{x}</p>
              ))}
            </div>
          )}
          {(d.evidence.length > 0 || d.where) && (
            <div>
              <div className="text-[11.5px] font-medium text-muted-foreground">{tr("health.evidenceLabel")}</div>
              <ul className="list-disc pl-4 text-muted-foreground">
                {d.where && <li className="font-mono text-[12px]">{d.where}</li>}
                {d.evidence.map((x) => (
                  <li key={x}>{x}</li>
                ))}
              </ul>
            </div>
          )}
          <div className="flex flex-wrap gap-1.5 pt-1">
            <Button variant="secondary" size="sm" onClick={onCopy}>
              <Copy />
              {tr("health.copyForAi")}
            </Button>
            {canFix && (
              <Button variant="secondary" size="sm" onClick={onFix}>
                <Wrench />
                {tr("health.fixWithSql")}
              </Button>
            )}
            {f.check === "personal_data" && (
              <Button variant="ghost" size="sm" onClick={() => useUi.getState().openEditConnection(connId, "agent")}>
                {tr("health.markSensitive")}
              </Button>
            )}
            {f.check === "superuser_account" && run.kind !== "sqlite" && (
              <Button variant="ghost" size="sm" onClick={() => useTabs.getState().openUsers(connId)}>
                {tr("health.openUsers")}
              </Button>
            )}
            {f.check === "no_local_snapshot" && (
              <Button variant="ghost" size="sm" onClick={() => useTabs.getState().openBackup(connId)}>
                {tr("health.openBackup")}
              </Button>
            )}
            <Button variant="ghost" size="sm" className="ml-auto" onClick={onIgnore}>
              <EyeOff />
              {tr("health.ignore")}
            </Button>
          </div>
        </div>
      )}
    </div>
  );
}

function Section({ title, icon, children }: { title: string; icon: React.ReactNode; children: React.ReactNode }) {
  const [open, setOpen] = useState(false);
  return (
    <div className="mt-4">
      <button className="flex items-center gap-1.5 text-[12.5px] font-medium" onClick={() => setOpen((o) => !o)} aria-expanded={open}>
        {open ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />}
        {icon}
        {title}
      </button>
      {open && <div className="mt-1.5 space-y-1 pl-5">{children}</div>}
    </div>
  );
}

export function NotCheckedList({ items }: { items: CheckResult[] }) {
  return (
    <div className="mt-4 rounded-lg border border-border bg-muted/30 px-3 py-2">
      <div className="mb-1 flex items-center gap-1.5 text-[12.5px] font-medium">
        <CircleHelp className="size-3.5 text-muted-foreground" />
        {tr("health.notCheckedHeading", { count: items.length })}
      </div>
      <p className="mb-1.5 text-[12px] text-muted-foreground">{tr("health.notCheckedNote")}</p>
      <ul className="selectable space-y-1.5 text-[12.5px]">
        {items.map((c) => {
          const t = notCheckedText(c);
          return (
            <li key={c.check}>
              <div className="font-medium">{checkName(c.check)}</div>
              <div className="text-muted-foreground">
                {sentences([t.why, t.how].filter(Boolean))}
              </div>
              {checkNotes(c).length > 0 && <div className="text-muted-foreground">{sentences(checkNotes(c))}</div>}
              {c.detail && <div className="font-mono text-[11.5px] text-muted-foreground/80">{tr("health.detail", { detail: c.detail })}</div>}
            </li>
          );
        })}
      </ul>
    </div>
  );
}

export function OkList({ items, defaultOpen = false }: { items: CheckResult[]; defaultOpen?: boolean }) {
  const [open, setOpen] = useState(defaultOpen);
  return (
    <div className="mt-4">
      <button className="flex items-center gap-1.5 text-[12.5px] font-medium" onClick={() => setOpen((o) => !o)} aria-expanded={open}>
        {open ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />}
        <CircleCheck className="size-3.5 text-success" />
        {tr("health.okHeading", { count: items.length })}
      </button>
      {open && (
        <ul className="selectable mt-1.5 space-y-1 pl-5 text-[12.5px]">
          {items.map((c) => {
            const notes = checkNotes(c);
            return (
              <li key={c.check}>
                <span>{checkName(c.check)}</span>
                {notes.length > 0 && <span className="text-muted-foreground"> — {sentences(notes)}</span>}
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}

