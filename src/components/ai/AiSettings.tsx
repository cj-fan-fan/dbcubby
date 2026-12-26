// 设置 › AI (1.9.0): where requests go (nothing by default), each source's settings, how many
// tables go along, the 核对 big-table threshold, and the request log. Loaded the first time the
// section opens.
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { FolderOpen, Loader2, RefreshCw, Trash2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";

import { Toggle } from "@/components/connection/formBits";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Input } from "@/components/ui/input";
import { type AiPrefs, aiApi, type LogContent, type LogEntry, plainHttpElsewhere, type PrefsInfo, seconds, SOURCE_LABELS, type SourceKind } from "@/lib/ai";
import { toDbError } from "@/lib/api";
import { shownKept } from "@/lib/notKept";
import { cn, formatCount } from "@/lib/utils";
import { locale, tr } from "@/i18n";

const selectClass =
  "h-6 rounded-md border border-input-border bg-input px-1.5 text-[12px] outline-none focus-visible:ring-2 focus-visible:ring-ring/40 disabled:opacity-50";

const SOURCES: { kind: SourceKind; hint: string }[] = [
  { kind: "none", get hint() { return tr("ai.noAICheckSQLStill"); } },
  {
    kind: "claudeCode",
    get hint() { return tr("ai.usesClaudeCodeMacClaude"); },
  },
  { kind: "anthropic", get hint() { return tr("ai.callsClaudeAPIDirectlyNeeds"); } },
  { kind: "openAi", get hint() { return tr("ai.openAICompatibleEndpointUsuallyLocal"); } },
];

const TASK_LABELS: Record<string, string> = {
  get generate() { return tr("ai.writeQuery"); },
  get fix() { return tr("ai.fix"); },
  get explain() { return tr("ai.explain"); },
  get slow() { return tr("ai.whySlow"); },
  get notes() { return tr("ai.notes"); },
  get ask() { return tr("qa.taskAsk"); },
  get summarize() { return tr("qa.taskSummarize"); },
  get overview() { return tr("qa.taskOverview"); },
  get cancelled() { return tr("notes.canceled"); },
};

const STATUS_LABELS: Record<string, string> = { get ok() { return tr("tabs.done"); }, get error() { return tr("agent.error"); }, get refused() { return tr("ai.declined"); }, get cancelled() { return tr("ai.canceled"); } };

export default function AiSettings() {
  const [info, setInfo] = useState<PrefsInfo | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [key, setKey] = useState("");
  const [openaiKey, setOpenaiKey] = useState("");

  useEffect(() => {
    aiApi.prefs().then(setInfo, (e) => setError(toDbError(e).message));
  }, []);

  const save = async (patch: Partial<AiPrefs>) => {
    if (!info) return;
    const prefs = { ...info.prefs, ...patch };
    setInfo({ ...info, prefs });
    try {
      setInfo(await aiApi.setPrefs(prefs));
      setError(null);
    } catch (e) {
      setInfo(info);
      setError(toDbError(e).message);
    }
  };

  const saveKey = async (which: "anthropic" | "openai", value: string) => {
    setBusy(true);
    try {
      setInfo(await aiApi.setKey(which, value));
      if (which === "anthropic") setKey("");
      else setOpenaiKey("");
      setError(null);
    } catch (e) {
      setError(toDbError(e).message);
    } finally {
      setBusy(false);
    }
  };

  const p = info?.prefs;
  return (
    <div className="flex flex-col gap-4">
      <section>
        <h3 className="text-[13px] font-semibold">AI</h3>
        <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
          {tr("ai.pressIQueryEditorDescribe")}</p>
      </section>

      {!info ? (
        <Loader2 className="size-4 animate-spin text-muted-foreground" />
      ) : (
        <>
          <section className="flex flex-col gap-1.5">
            <h4 className="text-[12.5px] font-medium">{tr("ai.aiSource")}</h4>
            <div className="overflow-hidden rounded-md border border-border">
              {SOURCES.map((s) => (
                <label
                  key={s.kind}
                  className={cn(
                    "flex cursor-default items-start gap-2 border-b border-border/60 px-2.5 py-2 last:border-b-0",
                    p?.source === s.kind && "bg-active/60",
                  )}
                >
                  <input
                    type="radio"
                    name="ai-source"
                    className="mt-0.5"
                    checked={p?.source === s.kind}
                    onChange={() => void save({ source: s.kind })}
                  />
                  <span className="min-w-0 flex-1">
                    <span className="text-[12.5px]">{SOURCE_LABELS[s.kind]}</span>
                    <span className="block text-xs leading-relaxed text-muted-foreground">{s.hint}</span>
                  </span>
                </label>
              ))}
            </div>
          </section>

          {p?.source === "claudeCode" && (
            <section className="flex flex-col gap-2 text-[12.5px]">
              <h4 className="font-medium">{tr("ai.localClaudeCode")}</h4>
              <div className="flex items-center gap-2 text-xs">
                {info.claudePath ? (
                  <span className="min-w-0 truncate text-muted-foreground" title={info.claudePath}>
                    {p.claudePath.trim() ? tr("ai.usingChoice") : tr("ai.usingOneFoundAutomatically")}
                    <span className="font-mono">{info.claudePath}</span>
                  </span>
                ) : (
                  <span className="text-warning">{tr("ai.claudeWasntFoundInstallClaude")}</span>
                )}
                <Button
                  size="sm"
                  variant="ghost"
                  className="ml-auto h-6 shrink-0"
                  disabled={busy}
                  onClick={() => {
                    void openDialog({ multiple: false, directory: false, title: tr("ai.chooseClaudeProgram") }).then((f) => {
                      if (typeof f === "string") void save({ claudePath: f });
                    });
                  }}
                >
                  <FolderOpen />
                  {tr("conn.choose")}</Button>
                <Button
                  size="sm"
                  variant="ghost"
                  className="h-6 shrink-0"
                  disabled={busy}
                  onClick={() => {
                    setBusy(true);
                    aiApi
                      .detectClaude()
                      .then(setInfo, (e) => setError(toDbError(e).message))
                      .finally(() => setBusy(false));
                  }}
                >
                  <RefreshCw />
                  {tr("ai.detectAgain")}</Button>
              </div>
              <TextField
                label={tr("ai.path")}
                placeholder={tr("ai.emptyFindAutomaticallyLocalBin")}
                value={p.claudePath}
                onSave={(v) => void save({ claudePath: v.trim() })}
                mono
              />
              <TextField
                label={tr("ai.model")}
                placeholder={tr("ai.emptyUsesClaudeCodesDefault")}
                value={p.claudeModel}
                onSave={(v) => void save({ claudeModel: v.trim() })}
              />
              <EffortField info={info} onSave={(effort) => void save({ effort })} />
            </section>
          )}

          {p?.source === "anthropic" && (
            <section className="flex flex-col gap-2 text-[12.5px]">
              <h4 className="font-medium">Claude API</h4>
              <div className="flex items-center gap-2">
                <span className="w-16 shrink-0 text-muted-foreground">API key</span>
                <Input
                  type="password"
                  value={key}
                  onChange={(e) => setKey(e.target.value)}
                  placeholder={info.hasAnthropicKey ? tr("ai.savedHiddenTypeNewOne") : "sk-ant-…"}
                  className="h-7 flex-1 font-mono text-xs"
                  autoComplete="off"
                  spellCheck={false}
                />
                <Button size="sm" variant="secondary" disabled={busy || !key.trim()} onClick={() => void saveKey("anthropic", key)}>
                  {tr("tabs.save")}</Button>
                {info.hasAnthropicKey && (
                  <Button size="sm" variant="ghost" className="text-destructive" disabled={busy} onClick={() => void saveKey("anthropic", "")}>
                    {tr("users.deleteVerb")}</Button>
                )}
              </div>
              <p className="-mt-1 pl-[72px] text-xs text-muted-foreground">{tr("ai.storedKeychainNeverWrittenAny")}</p>
              <div className="flex items-center gap-2">
                <span className="w-16 shrink-0 text-muted-foreground">{tr("ai.model")}</span>
                <select className={selectClass} value={p.anthropicModel} onChange={(e) => void save({ anthropicModel: e.target.value })}>
                  {info.models.map((m) => (
                    <option key={m} value={m}>
                      {m}
                    </option>
                  ))}
                </select>
              </div>
              <EffortField info={info} onSave={(effort) => void save({ effort })} />
              <div className="flex items-center gap-2">
                <Toggle checked={p.fallbacks} onChange={(v) => void save({ fallbacks: v })} label={tr("ai.retryAnotherModelWhenDeclined")} id="ai-fallbacks" />
                <label htmlFor="ai-fallbacks" className="text-xs text-muted-foreground">
                  {tr("ai.whenSafetyCheckDeclinesServer")}</label>
              </div>
            </section>
          )}

          {p?.source === "openAi" && (
            <section className="flex flex-col gap-2 text-[12.5px]">
              <h4 className="font-medium">{tr("ai.openAICompatibleEndpoint")}</h4>
              <TextField
                label={tr("ai.url")}
                placeholder="http://localhost:11434/v1"
                value={p.openaiBaseUrl}
                onSave={(v) => void save({ openaiBaseUrl: v.trim() })}
                mono
              />
              {plainHttpElsewhere(p.openaiBaseUrl) && (
                <p className="-mt-1 pl-[72px] text-xs text-warning">
                  {tr("ai.plainHttpAddressNotComputer")}</p>
              )}
              <TextField label={tr("ai.model")} placeholder={tr("ai.eGQwen25Coder")} value={p.openaiModel} onSave={(v) => void save({ openaiModel: v.trim() })} mono />
              <div className="flex items-center gap-2">
                <span className="w-16 shrink-0 text-muted-foreground">key</span>
                <Input
                  type="password"
                  value={openaiKey}
                  onChange={(e) => setOpenaiKey(e.target.value)}
                  placeholder={info.hasOpenaiKey ? tr("ai.savedHidden") : tr("ai.localModelsUsuallyDontNeed")}
                  className="h-7 flex-1 font-mono text-xs"
                  autoComplete="off"
                  spellCheck={false}
                />
                <Button size="sm" variant="secondary" disabled={busy || !openaiKey.trim()} onClick={() => void saveKey("openai", openaiKey)}>
                  {tr("tabs.save")}</Button>
                {info.hasOpenaiKey && (
                  <Button size="sm" variant="ghost" className="text-destructive" disabled={busy} onClick={() => void saveKey("openai", "")}>
                    {tr("users.deleteVerb")}</Button>
                )}
              </div>
              <p className="text-xs text-muted-foreground">{tr("ai.connectionsSetLocalLANModels")}</p>
            </section>
          )}

          <section className="flex flex-col gap-1.5 text-[12.5px]">
            <h4 className="font-medium">{tr("ai.tablesSentAI")}</h4>
            <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
              <NumberField label={tr("ai.up")} unit={tr("ai.tablesWord")} value={p?.maxTables} min={1} max={40} onSave={(v) => void save({ maxTables: v })} />
              <NumberField label={tr("ai.checkBigTables")} unit={tr("ai.rows")} value={p?.bigTableRows} min={1000} max={1_000_000_000} onSave={(v) => void save({ bigTableRows: v })} />
            </div>
            <p className="text-xs text-muted-foreground">
              {tr("ai.picksTablesRelatedQuestionMac")}</p>
          </section>

          <RequestLog />
        </>
      )}
      {error && <div className="text-xs text-destructive">{error}</div>}
    </div>
  );
}

function EffortField({ info, onSave }: { info: PrefsInfo; onSave: (v: string) => void }) {
  return (
    <div className="flex items-center gap-2">
      <span className="w-16 shrink-0 text-muted-foreground">{tr("ai.thinking")}</span>
      <select className={selectClass} value={info.prefs.effort} onChange={(e) => onSave(e.target.value)}>
        {info.efforts.map((m) => (
          <option key={m} value={m}>
            {{ low: tr("ai.lowFast"), medium: tr("ai.medium"), high: tr("ai.high"), xhigh: tr("ai.veryHigh"), max: tr("ai.maxSlow") }[m] ?? m}
          </option>
        ))}
      </select>
      <span className="text-xs text-muted-foreground">{tr("ai.higherSlowerRaiseComplexQuestions")}</span>
    </div>
  );
}

function TextField({
  label,
  value,
  placeholder,
  onSave,
  mono,
}: {
  label: string;
  value: string;
  placeholder?: string;
  onSave: (v: string) => void;
  mono?: boolean;
}) {
  const [text, setText] = useState(value);
  useEffect(() => setText(value), [value]);
  return (
    <div className="flex items-center gap-2">
      <span className="w-16 shrink-0 text-muted-foreground">{label}</span>
      <Input
        value={text}
        onChange={(e) => setText(e.target.value)}
        onBlur={() => text !== value && onSave(text)}
        onKeyDown={(e) => e.key === "Enter" && (e.target as HTMLInputElement).blur()}
        placeholder={placeholder}
        className={cn("h-7 flex-1 text-xs", mono && "font-mono")}
        spellCheck={false}
      />
    </div>
  );
}

function NumberField({
  label,
  unit,
  value,
  min,
  max,
  onSave,
}: {
  label: string;
  unit: string;
  value: number | undefined;
  min: number;
  max: number;
  onSave: (v: number) => void;
}) {
  const [text, setText] = useState("");
  useEffect(() => setText(value !== undefined ? String(value) : ""), [value]);
  const commit = () => {
    const n = Number.parseInt(text.replace(/[,_\s]/g, ""), 10);
    if (!Number.isFinite(n)) return setText(value !== undefined ? String(value) : "");
    const v = Math.min(max, Math.max(min, n));
    setText(String(v));
    if (v !== value) onSave(v);
  };
  return (
    <label className="flex items-center gap-1.5">
      <span className="text-muted-foreground">{label}</span>
      <Input
        value={text}
        onChange={(e) => setText(e.target.value)}
        onBlur={commit}
        onKeyDown={(e) => e.key === "Enter" && commit()}
        className="h-6 w-24 text-right text-xs tabular-nums"
      />
      <span className="text-muted-foreground">{unit}</span>
    </label>
  );
}

function RequestLog() {
  const [list, setList] = useState<LogEntry[] | null>(null);
  const [open, setOpen] = useState<number | null>(null);
  const [content, setContent] = useState<LogContent | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(() => {
    aiApi.log(200).then(setList, (e) => setError(toDbError(e).message));
  }, []);
  useEffect(load, [load]);

  const show = async (e: LogEntry) => {
    if (open === e.id) {
      setOpen(null);
      return;
    }
    setOpen(e.id);
    setContent(null);
    if (e.hasContent) aiApi.logContent(e.id).then(setContent, (x) => setError(toDbError(x).message));
  };

  const time = (ms: number) =>
    new Date(ms).toLocaleString(locale(), { hour12: false, month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", second: "2-digit" });
  const tokens = (e: LogEntry) => {
    if (e.inputTokens === null && e.outputTokens === null) return "—";
    const input = (e.inputTokens ?? 0) + (e.cacheReadTokens ?? 0) + (e.cacheWriteTokens ?? 0);
    return `${formatCount(input)} / ${formatCount(e.outputTokens ?? 0)}`;
  };

  return (
    <section className="flex flex-col gap-1.5 text-[12.5px]">
      <div className="flex items-center gap-2">
        <h4 className="font-medium">{tr("ai.aiRequestLog")}</h4>
        <Button size="sm" variant="ghost" className="ml-auto h-6" onClick={load}>
          <RefreshCw />
          {tr("sidebar.refresh")}</Button>
        <Button
          size="sm"
          variant="ghost"
          className="h-6 text-destructive"
          disabled={!list?.length}
          onClick={async () => {
            if (!(await confirmAction({ title: tr("ai.clearAIRequestLog"), message: tr("ai.allRecordsSavedSentContent"), confirmLabel: tr("settings.clear"), tone: "danger" }))) return;
            aiApi.clearLog().then(load, (e) => setError(toDbError(e).message));
          }}
        >
          <Trash2 />
          {tr("settings.clear")}</Button>
      </div>
      <p className="text-xs text-muted-foreground">{tr("ai.timeSourceModelConnectionTokens")}</p>
      <div className="max-h-72 overflow-auto rounded-md border border-border">
        {list === null ? (
          <div className="px-3 py-2 text-xs text-muted-foreground">{tr("agent.loading")}</div>
        ) : list.length === 0 ? (
          <div className="px-3 py-2 text-xs text-muted-foreground">{tr("ai.noRequestsYet")}</div>
        ) : (
          <table className="w-full text-xs">
            <thead className="sticky top-0 bg-muted text-left text-muted-foreground">
              <tr>
                <th className="px-1.5 py-1 font-normal">{tr("ai.timePurposeResult")}</th>
                <th className="px-1.5 py-1 font-normal">{tr("ai.sourceModel")}</th>
                <th className="px-1.5 py-1 font-normal">{tr("common.connection")}</th>
                <th className="px-1.5 py-1 text-right font-normal" title={tr("ai.tokensInputOutputDurationFirst")}>{tr("ai.tokensDuration")}</th>
              </tr>
            </thead>
            <tbody>
              {list.map((e) => (
                <LogRow key={e.id} e={e} open={open === e.id} content={open === e.id ? content : null} onClick={() => void show(e)} time={time} tokens={tokens} />
              ))}
            </tbody>
          </table>
        )}
      </div>
      {error && <div className="text-xs text-destructive">{error}</div>}
    </section>
  );
}

function LogRow({
  e,
  open,
  content,
  onClick,
  time,
  tokens,
}: {
  e: LogEntry;
  open: boolean;
  content: LogContent | null;
  onClick: () => void;
  time: (ms: number) => string;
  tokens: (e: LogEntry) => string;
}) {
  return (
    <>
      <tr className={cn("cursor-default border-t border-border/60 hover:bg-hover", open && "bg-active")} onClick={onClick}>
        {/* Two lines per cell: the settings pane is too narrow for one column per field. */}
        <td className="px-1.5 py-1 whitespace-nowrap">
          <div className="tabular-nums">{time(e.at)}</div>
          <div className="text-muted-foreground">
            {TASK_LABELS[e.task] ?? e.task}
            <span className={cn(e.status !== "ok" && "text-destructive")} title={e.error ?? undefined}>
              {" · "}
              {STATUS_LABELS[e.status] ?? e.status}
            </span>
          </div>
        </td>
        <td className="max-w-[110px] px-1.5 py-1" title={`${e.source} · ${e.model}`}>
          <div className="truncate">{e.source}</div>
          <div className="truncate text-muted-foreground">{e.model || tr("ai.defaultModel")}</div>
        </td>
        <td className="max-w-[100px] px-1.5 py-1" title={`${e.connName} / ${e.database}`}>
          <div className="truncate">{e.connName}</div>
          <div className="truncate text-muted-foreground">{e.database}</div>
        </td>
        <td className="px-1.5 py-1 text-right whitespace-nowrap tabular-nums">
          <div>{tokens(e)}</div>
          <div className="text-muted-foreground">
            {e.firstMs !== null ? `${seconds(e.firstMs)} / ` : ""}
            {seconds(e.totalMs)}
          </div>
        </td>
      </tr>
      {open && (
        <tr>
          <td colSpan={4} className="bg-muted/50 px-2 py-1.5">
            {e.error && <div className="selectable mb-1 text-destructive">{e.error}</div>}
            {!e.hasContent ? (
              <div className="text-muted-foreground">{tr("ai.sentContentOlder")}</div>
            ) : !content ? (
              <Loader2 className="size-3.5 animate-spin text-muted-foreground" />
            ) : (
              <div className="flex flex-col gap-1">
                <div className="text-muted-foreground">{tr("ai.sentContent")}</div>
                <pre className="selectable max-h-48 overflow-auto rounded border border-border bg-background px-2 py-1 font-mono text-[11px] whitespace-pre-wrap [overflow-wrap:anywhere]">
                  {shownKept(content.sent) ?? ""}
                </pre>
                {content.answer && (
                  <>
                    <div className="text-muted-foreground">{tr("ai.answer")}</div>
                    <pre className="selectable max-h-48 overflow-auto rounded border border-border bg-background px-2 py-1 font-mono text-[11px] whitespace-pre-wrap [overflow-wrap:anywhere]">
                      {shownKept(content.answer)}
                    </pre>
                  </>
                )}
              </div>
            )}
          </td>
        </tr>
      )}
    </>
  );
}
