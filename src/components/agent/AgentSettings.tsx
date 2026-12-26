// 设置 › AI agent (1.7.0): the master switch (first time: what it means), the limits of every
// call, every connection's level, and setting up clients (Claude Code, Cursor, Codex, Claude
// Desktop). Loaded the first time the section opens.
import { writeText } from "@/lib/clipboard";
import { AlertTriangle, Check, Copy, Loader2, Pause, Play, Settings2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { DbIcon } from "@/components/connection/DbIcon";
import { Toggle } from "@/components/connection/formBits";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Input } from "@/components/ui/input";
import { agentApi, type AgentLevel, type ClientsInfo, type ConnAgentInfo, type Registered, TOOL_NAMES } from "@/lib/agent";
import { levelChoices, levelLabel } from "@/lib/agentText";
import { api, toDbError } from "@/lib/api";
import type { AgentSettings as Limits, SettingsInfo } from "@/lib/types";
import { cn } from "@/lib/utils";
import { useAgent } from "@/stores/agent";
import { useUi } from "@/stores/ui";
import { tr } from "@/i18n";

const intro = () => tr("agent.intro");

const selectClass = "h-6 rounded-md border border-input-border bg-input px-1.5 text-[12px] outline-none focus-visible:ring-2 focus-visible:ring-ring/40 disabled:opacity-50";

export default function AgentSettings() {
  const status = useAgent((s) => s.status);
  const [info, setInfo] = useState<SettingsInfo | null>(null);
  const [conns, setConns] = useState<ConnAgentInfo[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    api.settingsGet().then(setInfo, (e) => setError(toDbError(e).message));
    agentApi.accessList().then(setConns, (e) => setError(toDbError(e).message));
    void useAgent.getState().refresh();
  }, []);

  const enabled = !!status?.enabled;
  const setEnabled = async (on: boolean) => {
    if (on && !info?.settings.agent.introSeen) {
      const ok = await confirmAction({ title: tr("agent.turnAIAgentAccess"), message: intro(), confirmLabel: tr("agent.turn") });
      if (!ok) return;
    }
    setBusy(true);
    try {
      useAgent.getState().setStatus(await agentApi.setEnabled(on));
      if (info) setInfo({ ...info, settings: { ...info.settings, agent: { ...info.settings.agent, enabled: on, introSeen: info.settings.agent.introSeen || on } } });
      setError(null);
    } catch (e) {
      setError(toDbError(e).message);
    } finally {
      setBusy(false);
    }
  };

  const saveLimits = async (patch: Partial<Limits>) => {
    if (!info) return;
    const settings = { ...info.settings, agent: { ...info.settings.agent, ...patch } };
    setInfo({ ...info, settings });
    try {
      await api.settingsSave(settings);
      setError(null);
    } catch (e) {
      setInfo(info);
      setError(toDbError(e).message);
    }
  };

  const setLevel = async (c: ConnAgentInfo, level: AgentLevel) => {
    try {
      const next = await agentApi.accessSet(c.connId, level, c.access.sensitive);
      setConns((list) => list?.map((x) => (x.connId === c.connId ? next : x)) ?? null);
      setError(null);
    } catch (e) {
      setError(toDbError(e).message);
    }
  };

  const limits = info?.settings.agent;
  return (
    <div className="flex flex-col gap-4">
      <section>
        <h3 className="text-[13px] font-semibold">{tr("agent.aiAgentTitle")}</h3>
        <p className="mt-1 text-xs leading-relaxed text-muted-foreground">{intro()}</p>
      </section>

      <div className="flex items-center gap-2.5">
        <Toggle checked={enabled} onChange={(v) => void setEnabled(v)} label={tr("agent.allowAIAgentAccess")} id="agent-enabled" />
        <label htmlFor="agent-enabled" className="text-[13px]">
          {tr("agent.allowAIAgentAccess")}</label>
        {busy && <Loader2 className="size-3.5 animate-spin text-muted-foreground" />}
        {enabled && status && (
          <Button
            size="sm"
            variant={status.paused ? "secondary" : "ghost"}
            className={cn("ml-auto", !status.paused && "text-destructive")}
            onClick={() => void agentApi.pause(!status.paused).then((s) => useAgent.getState().setStatus(s), (e) => setError(toDbError(e).message))}
          >
            {status.paused ? <Play /> : <Pause />}
            {status.paused ? tr("agent.resumeAccess") : tr("agent.pauseAllAgentAccess")}
          </Button>
        )}
      </div>
      {enabled && status && (
        <div className="-mt-2 text-xs text-muted-foreground">
          {status.error ? (
            <span className="text-destructive">{status.error}</span>
          ) : status.listening ? (
            tr("agent.connectedConnectionsOpen", { state: status.paused ? tr("agent.paused") : tr("agent.waitingAgentsConnect"), clientsCount: status.clients.length, openConnections: status.openConnections })
          ) : (
            tr("agent.serviceNotRunning")
          )}
          {status.pauseNote && <div className="mt-1 text-warning">{status.pauseNote}</div>}
        </div>
      )}

      <section className="flex flex-col gap-2">
        <h4 className="text-[12.5px] font-medium">{tr("agent.limitsPerCall")}</h4>
        <div className="flex flex-wrap items-center gap-x-4 gap-y-2 text-[12.5px]">
          <NumberField label={tr("explain.rowsHeader")} unit={tr("explain.rowsUnit")} value={limits?.maxRows} min={1} max={5000} fallback={200} onSave={(v) => void saveLimits({ maxRows: v })} />
          <NumberField label={tr("agent.resultSize")} unit="KB" value={limits?.maxKb} min={16} max={4096} fallback={256} onSave={(v) => void saveLimits({ maxKb: v })} />
          <NumberField label={tr("mongo.timeout")} unit={tr("status.s")} value={limits?.timeoutSecs} min={1} max={600} fallback={30} onSave={(v) => void saveLimits({ timeoutSecs: v })} />
        </div>
        <p className="text-xs text-muted-foreground">{tr("agent.resultsOverLimitTruncatedAgent")}</p>
      </section>

      <section className="flex flex-col gap-1.5">
        <h4 className="text-[12.5px] font-medium">{tr("agent.connections")}</h4>
        <p className="text-xs text-muted-foreground">{tr("agent.eachConnectionOffDefaultSensitive")}</p>
        <p className="text-xs text-muted-foreground">
          {tr("agent.readOnlyBackedDatabasesRead")}</p>
        <div className="overflow-hidden rounded-md border border-border">
          {conns === null ? (
            <div className="px-3 py-2 text-xs text-muted-foreground">{tr("agent.loading")}</div>
          ) : conns.length === 0 ? (
            <div className="px-3 py-2 text-xs text-muted-foreground">{tr("sidebar.noConnectionsYet")}</div>
          ) : (
            conns.map((c) => {
              const choices = levelChoices(c.kind, c.environment);
              return (
                <div key={c.connId} className="flex items-center gap-2 border-b border-border/60 px-2.5 py-1.5 text-[12.5px] last:border-b-0">
                  <DbIcon kind={c.kind} className="size-4 shrink-0" />
                  {/* Long names are cut; labels that don't fit beside the name go below it. */}
                  <div className="flex min-w-0 flex-1 flex-wrap items-center gap-x-2 gap-y-0.5 whitespace-nowrap">
                    <span className="max-w-full grow truncate" title={c.name}>{c.name}</span>
                    {c.environment === "prod" && <span className="rounded-[3px] bg-destructive/15 px-1 text-[10.5px] text-destructive">{tr("schemaDiff.productionLabel")}</span>}
                    {c.access.account && <span className="rounded-[3px] bg-muted-foreground/12 px-1 text-[10.5px] text-muted-foreground" title={tr("agent.agentUsesOwnDatabaseAccount")}>{tr("agent.ownAccount")}</span>}
                    {c.access.sensitive.length > 0 && (
                      <span className="rounded-[3px] bg-muted-foreground/12 px-1 text-[10.5px] text-muted-foreground">{tr("agent.hidden", { sensitiveCount: c.access.sensitive.length })}</span>
                    )}
                    {c.effective !== c.access.level && (
                      <span className="text-[11px] text-warning" title={tr("agent.productionConnections")}>
                        {tr("agent.effective", { effective: levelLabel(c.effective) })}
                      </span>
                    )}
                  </div>
                  <select
                    className={cn(selectClass, "w-36 shrink-0")}
                    value={c.access.level}
                    aria-label={tr("agent.agentAccessName", { name: c.name })}
                    onChange={(e) => void setLevel(c, e.target.value as AgentLevel)}
                  >
                    {choices.map((ch) => (
                      <option key={ch.value} value={ch.value} disabled={!!ch.disabled} title={ch.disabled ?? ch.hint}>
                        {ch.label}
                        {ch.disabled ? tr("agent.notAvailableProductionConnections") : ""}
                      </option>
                    ))}
                  </select>
                  <button
                    className="shrink-0 rounded p-0.5 text-muted-foreground hover:bg-hover hover:text-foreground"
                    title={tr("agent.sensitiveColumnsOwnAccount")}
                    aria-label={tr("agent.agentSettings", { name: c.name })}
                    onClick={() => {
                      useUi.getState().closeSettings();
                      useUi.getState().openEditConnection(c.connId, "agent");
                    }}
                  >
                    <Settings2 className="size-3.5" />
                  </button>
                </div>
              );
            })
          )}
        </div>
      </section>

      <ClientSetup above={conns !== null || error !== null} />
      {error && <div className="text-xs text-destructive">{error}</div>}
    </div>
  );
}

function NumberField({ label, unit, value, min, max, fallback, onSave }: { label: string; unit: string; value: number | undefined; min: number; max: number; fallback: number; onSave: (v: number) => void }) {
  const [text, setText] = useState("");
  useEffect(() => setText(value !== undefined ? String(value) : ""), [value]);
  const commit = () => {
    const n = Number.parseInt(text, 10);
    const v = Number.isFinite(n) ? Math.min(max, Math.max(min, n)) : fallback;
    setText(String(v));
    if (v !== value) onSave(v);
  };
  return (
    <label className="flex items-center gap-1.5">
      {label}
      <Input
        className="h-6 w-20 text-[12px]"
        inputMode="numeric"
        value={text}
        disabled={value === undefined}
        onChange={(e) => setText(e.target.value)}
        onBlur={commit}
        onKeyDown={(e) => e.key === "Enter" && commit()}
      />
      <span className="text-muted-foreground">
        {tr("agent.unitWithRange", { unit, min, max })}</span>
    </label>
  );
}

function shellQuote(s: string): string {
  return /^[\w@%+=:,./-]+$/.test(s) ? s : `'${s.replace(/'/g, `'\\''`)}'`;
}

function CopyBlock({ title, text }: { title: string; text: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <div className="flex flex-col gap-1">
      <div className="flex items-center text-[12px]">
        {title}
        <button
          className="ml-auto flex items-center gap-1 rounded px-1 text-[11.5px] text-muted-foreground hover:bg-hover hover:text-foreground"
          onClick={() =>
            void writeText(text).then(() => {
              setCopied(true);
              window.setTimeout(() => setCopied(false), 1200);
            })
          }
        >
          {copied ? <Check className="size-3 text-success" /> : <Copy className="size-3" />}
          {copied ? tr("tabs.copied") : tr("common.copy")}
        </button>
      </div>
      {/* Long paths wrap: a horizontal scrollbar would cover the last line. Copy gives the original text. */}
      <pre className="selectable overflow-auto whitespace-pre-wrap break-all rounded-md border border-border bg-muted px-2.5 py-1.5 font-mono text-[11px] leading-[16px]">
        {text}
      </pre>
    </div>
  );
}

/** Claude Code in one click (the command is shown first), the others as snippets. */
function ClientSetup({ above }: { above: boolean }) {
  const [info, setInfo] = useState<ClientsInfo | null>(null);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<{ ok: boolean; text: string } | null>(null);
  const load = () => void agentApi.clientsInfo().then(setInfo, (e) => setMessage({ ok: false, text: toDbError(e).message }));
  useEffect(load, []);

  // 「去更新」 opens the settings here. Once, when this and the list above have their full height.
  const section = useRef<HTMLElement>(null);
  const toClients = useUi((s) => s.settingsSpot === "clients");
  useEffect(() => {
    if (!toClients || !info || !above) return;
    section.current?.scrollIntoView({ block: "start" });
    useUi.setState({ settingsSpot: null });
  }, [toClients, info, above]);

  const run = async (add: boolean) => {
    if (!info) return;
    const command = add ? info.addCommand : info.removeCommand;
    if (!command) return;
    const ok = await confirmAction({
      title: add ? tr("agent.addClaudeCode") : tr("agent.removeClaudeCode"),
      message: add
        ? tr("agent.runsCommandBelowAddDB")
        : tr("agent.runsCommandBelowRemoveDB"),
      detail: command,
      confirmLabel: add ? tr("mongo.addAction") : tr("common.remove"),
      tone: add ? "default" : "danger",
    });
    if (!ok) return;
    setBusy(true);
    try {
      const out = add ? await agentApi.claudeAdd() : await agentApi.claudeRemove();
      setMessage({ ok: true, text: out || (add ? tr("agent.addedTypeMcpClaudeCode") : tr("agent.removed")) });
    } catch (e) {
      setMessage({ ok: false, text: toDbError(e).message });
    } finally {
      setBusy(false);
      load();
    }
  };

  /** 1.15.1: the old path → this program, after showing exactly what changes. */
  const update = async (r: Registered) => {
    if (!info) return;
    const tool = TOOL_NAMES[r.tool];
    const ok = await confirmAction({
      title: tr("agent.updateRegistrationTitle", { tool }),
      message: r.tool === "claudeCode" ? tr("agent.updateClaudeMessage") : tr("agent.updateFileMessage", { file: r.file }),
      detail: `- ${r.program}\n+ ${info.program}`,
      confirmLabel: tr("agent.updateRegistration"),
    });
    if (!ok) return;
    setBusy(true);
    try {
      await agentApi.registrationUpdate(r.tool, r.server, r.program);
      setMessage({ ok: true, text: tr("agent.registrationUpdated", { tool }) });
    } catch (e) {
      const err = toDbError(e);
      setMessage({ ok: false, text: [err.message, err.detail, err.hint].filter(Boolean).join("\n") });
    } finally {
      setBusy(false);
      load();
    }
  };

  return (
    <section ref={section} className="flex scroll-mt-4 flex-col gap-2">
      <h4 className="text-[12.5px] font-medium">{tr("agent.connectAgents")}</h4>
      {info?.warning && (
        <div className="flex items-start gap-1.5 rounded-md bg-warning/10 px-2.5 py-1.5 text-xs text-warning">
          <AlertTriangle className="mt-px size-3.5 shrink-0" />
          <span>{info.warning}</span>
        </div>
      )}
      {info?.registered
        .filter((r) => r.state !== "current")
        .map((r) => <StaleRegistration key={`${r.tool}/${r.project ?? ""}/${r.server}/${r.program}`} reg={r} info={info} busy={busy} onUpdate={() => void update(r)} />)}
      <div className="flex items-baseline gap-2 text-[12.5px]">
        <span className="shrink-0 whitespace-nowrap">Claude Code</span>
        {info === null ? (
          <Loader2 className="size-3.5 animate-spin text-muted-foreground" />
        ) : info.devBuild ? (
          <span className="text-xs text-muted-foreground">
            {tr("agent.devBuildDoesntOfferOne")}</span>
        ) : info.claudeAdded ? (
          <>
            {!claudeGone(info) && (
              <span className="flex items-center gap-1 text-success">
                <Check className="size-3.5" />
                {tr("agent.added")}
              </span>
            )}
            <Button size="sm" variant="ghost" className="text-destructive" disabled={busy || !info.removeCommand} onClick={() => void run(false)}>
              {tr("common.remove")}</Button>
          </>
        ) : info.claudePath ? (
          <Button size="sm" disabled={busy || !info.addCommand} onClick={() => void run(true)}>
            {busy && <Loader2 className="animate-spin" />}
            {tr("agent.addClaude")}</Button>
        ) : (
          <span className="text-xs text-muted-foreground">{tr("agent.claudeCommandWasntFoundInstall")}</span>
        )}
      </div>
      {message && <div className={cn("selectable text-xs whitespace-pre-wrap", message.ok ? "text-muted-foreground" : "text-destructive")}>{message.text}</div>}
      {info && (
        <>
          <CopyBlock title={tr("agent.claudeCodeCommandLine")} text={info.addCommand ?? `claude mcp add --scope user dbclient -- ${shellQuote(info.program)} --mcp`} />
          <CopyBlock title={tr("agent.cursorCursorMcpJson")} text={info.cursor} />
          <CopyBlock title={tr("agent.codexCodexConfigToml")} text={info.codex} />
          <CopyBlock title={tr("agent.claudeDesktopClaudeDesktopConfig")} text={info.claudeDesktop} />
        </>
      )}
    </section>
  );
}

/** Claude Code has it added, but the program is gone: the notice above says so, no green 「已添加」. */
export const claudeGone = (info: ClientsInfo) => info.registered.some((r) => r.tool === "claudeCode" && !r.project && r.server === "dbclient" && r.state === "missing");

/** One tool that starts the app from an old path (or one that is gone), with one way to change
 *  it: 「更新」, two commands for a project's own registration, or the file to edit. */
export function StaleRegistration({ reg, info, busy, onUpdate }: { reg: Registered; info: ClientsInfo; busy: boolean; onUpdate: () => void }) {
  const tool = TOOL_NAMES[reg.tool];
  const gone = reg.state === "missing";
  // Not from a copy outside the Applications folder: its path wouldn't last either (the notice
  // above says to move it first). A development build says so next to Claude Code.
  const canFix = info.installed && !info.devBuild;
  const canUpdate = canFix && reg.simple && !reg.project && (reg.tool !== "claudeCode" || !!info.claudePath);
  const claude = shellQuote(info.claudePath ?? "claude");
  if (reg.state === "mentioned")
    return (
      <div data-testid="stale-registration" className="flex items-start gap-1.5 rounded-md bg-muted px-2.5 py-1.5 text-xs text-muted-foreground">
        <AlertTriangle className="mt-px size-3.5 shrink-0" />
        <span className="selectable min-w-0 break-words">{tr("agent.registeredMentioned", { file: reg.file })}</span>
      </div>
    );
  return (
    <div
      data-testid="stale-registration"
      className={cn("flex items-start gap-1.5 rounded-md px-2.5 py-1.5 text-xs", gone ? "bg-destructive/10 text-destructive" : reg.state === "oldApp" ? "bg-warning/10 text-warning" : "bg-muted text-muted-foreground")}
    >
      <AlertTriangle className="mt-px size-3.5 shrink-0" />
      <div className="flex min-w-0 flex-1 flex-col gap-0.5">
        <span>{gone ? tr("agent.registeredMissing", { tool }) : reg.state === "oldApp" ? tr("agent.registeredOldApp", { tool }) : tr("agent.registeredOther", { tool })}</span>
        <span className="selectable break-all font-mono text-[11px] opacity-85">{reg.program}</span>
        {canFix && !reg.simple && <span>{tr("agent.registeredByHand", { file: reg.file })}</span>}
        {canFix && reg.simple && reg.project && (
          <div className="flex flex-col gap-1 text-foreground">
            <span className="selectable break-words">{tr("agent.registeredProject", { project: reg.project })}</span>
            <CopyBlock title={tr("agent.registeredProjectRemove")} text={`${claude} mcp remove --scope local ${reg.server}`} />
            <CopyBlock title={tr("agent.registeredProjectAdd")} text={`${claude} mcp add --scope local ${reg.server} -- ${shellQuote(info.program)} --mcp`} />
          </div>
        )}
        {canFix && reg.simple && !reg.project && !canUpdate && <span>{tr("agent.claudeCommandWasntFoundInstall")}</span>}
      </div>
      {canUpdate && (
        <Button size="sm" variant="secondary" className="shrink-0" disabled={busy} onClick={onUpdate}>
          {tr("agent.updateRegistrationEllipsis")}
        </Button>
      )}
    </div>
  );
}
