// ⌘I 「想查什么？」 and the other AI helpers of a query tab (1.9.0): one line to ask, the
// explanation as it arrives, the assumptions, the SQL shown as a diff in the editor (nothing
// changes until 接受, nothing runs by itself), follow-ups that change the previous version,
// 帮我改, 解释, 为什么慢, and 发送内容预览 of exactly what goes out. Loaded on first use.
import { writeText } from "@/lib/clipboard";
import { Copy, Eye, FileCode2, Gauge, ListChecks, Loader2, Settings, Sparkles, Square, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";

import type { Proposal } from "@/components/ai/aiDiff";
import type { EditorContext } from "@/components/editor/SqlEditor";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { ProdBadge } from "@/components/ui/toolbar";
import {
  type AiEvent,
  type AiResult,
  type AiTask,
  aiApi,
  type AskArgs,
  type Preview,
  SEND_LABELS,
  seconds,
  type Turn,
} from "@/lib/ai";
import type { DbError, DbKind } from "@/lib/types";
import { cn, formatCount, uid } from "@/lib/utils";
import { type BarRequest, useAiUi } from "@/stores/ai";
import { useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";

import { aiBarHoldsWork, stopOnUnmount } from "@/lib/aiBarDraft";
import { notSingle, writes } from "@/lib/aiPlan";
import { useLocalDraft } from "@/lib/localDrafts";
import { estimate, type Estimate, planText } from "./plan";
import { tr, trx } from "@/i18n";

export interface AiEditor {
  aiContext: () => EditorContext;
  propose: (p: Proposal) => Promise<void>;
  clearProposal: () => void;
}

interface Props {
  tabId: string;
  connId: string;
  database: string | null;
  kind: DbKind;
  prod: boolean;
  request: BarRequest;
  editor: () => AiEditor | null;
}

const TASK_TITLE: Record<AiTask, string> = {
  get generate() { return tr("ai.writeQuery"); },
  get fix() { return tr("ai.fix"); },
  get explain() { return tr("ai.explain"); },
  get slow() { return tr("ai.whySlow"); },
  get notes() { return tr("ai.notes"); },
};

type Phase =
  | { kind: "idle" }
  | { kind: "planning"; analyze: boolean }
  | { kind: "running"; requestId: string; started: number; source?: string; model?: string; tables?: string[]; firstAt?: number }
  | { kind: "done"; result: AiResult; task: AiTask }
  | { kind: "error"; error: DbError };

const EDITOR_LIMIT = 12_000;

export function AiPromptBar({ tabId, connId, database, kind, prod, request, editor }: Props) {
  const [question, setQuestion] = useState("");
  const [phase, setPhase] = useState<Phase>({ kind: "idle" });
  const [streamed, setStreamed] = useState("");
  const [turns, setTurns] = useState<Turn[]>([]);
  const [pending, setPending] = useState<{ question: string; sql: string } | null>(null);
  const [lastRange, setLastRange] = useState<{ from: number; to: number; sql: string } | null>(null);
  const [est, setEst] = useState<(Estimate & { running?: boolean }) | null>(null);
  const [lint, setLint] = useState<{ warn: number; info: number; danger: number } | null>(null);
  const [preview, setPreview] = useState<Preview | null>(null);
  const [previewError, setPreviewError] = useState<DbError | null>(null);
  /** The last preview's request: sent as is when the run has the same arguments. */
  const previewed = useRef<{ id: string; args: string } | null>(null);
  const [now, setNow] = useState(() => performance.now());
  const input = useRef<HTMLInputElement>(null);
  const runningId = useRef<string | null>(null);
  /** Cleared on unmount: a request still being prepared (EXPLAIN first) is then not sent. */
  const mounted = useRef(true);
  const sql = kind !== "mongodb";
  const task = request.task;

  // Ticking clock while waiting.
  useEffect(() => {
    if (phase.kind !== "running") return;
    const t = window.setInterval(() => setNow(performance.now()), 100);
    return () => window.clearInterval(t);
  }, [phase.kind]);

  const close = useCallback(() => {
    if (runningId.current) void aiApi.cancel(runningId.current);
    editor()?.clearProposal();
    useAiUi.getState().closeBar(tabId);
  }, [editor, tabId]);

  /** What the request says besides the question (same for the preview and the run). */
  const buildArgs = useCallback(
    (t: AiTask, q: string, extra: { plan?: string } = {}): AskArgs | null => {
      const ctx = editor()?.aiContext();
      if (!ctx) return null;
      const doc = ctx.doc.length > EDITOR_LIMIT ? tr("ai.restOmitted", { doc: ctx.doc.slice(0, EDITOR_LIMIT) }) : ctx.doc;
      const stmt = ctx.selection.text.trim() || ctx.statement?.text || "";
      switch (t) {
        case "generate":
          return { connId, database, task: t, input: { question: q, history: turns, editor: doc, selection: ctx.selection.text } };
        case "fix":
          return {
            connId,
            database,
            task: t,
            input: { question: q, sql: request.fix?.sql ?? stmt, error: request.fix?.error ?? "", editor: doc },
          };
        case "explain":
          return { connId, database, task: t, input: { question: q, sql: stmt } };
        case "slow":
          return { connId, database, task: t, input: { question: q, sql: stmt, plan: extra.plan ?? "" } };
        default:
          return null;
      }
    },
    [connId, database, editor, request.fix, turns],
  );

  /** Where an answer's SQL goes: the fixed statement, the selection, the previous version, or a new line. */
  const target = useCallback(
    (t: AiTask, ctx: EditorContext): { from: number; to: number; lead: string } => {
      if (t === "fix" && request.fix) {
        const { from, to, sql: text } = request.fix;
        if (ctx.doc.slice(from, to) === text) return { from, to, lead: "" };
        const at = ctx.doc.indexOf(text);
        if (at >= 0) return { from: at, to: at + text.length, lead: "" };
      }
      if (ctx.selection.to > ctx.selection.from) return { ...ctx.selection, lead: "" };
      if (t === "generate" && turns.length > 0 && lastRange && ctx.doc.slice(lastRange.from, lastRange.to) === lastRange.sql) {
        return { from: lastRange.from, to: lastRange.to, lead: "" };
      }
      if (ctx.doc.trim() === "") return { from: 0, to: ctx.doc.length, lead: "" };
      // After the statement at the cursor (or the end of the cursor's line), on lines of its own.
      const at = ctx.statement && ctx.selection.from <= ctx.statement.to + 1 ? ctx.statement.to : ctx.selection.from;
      const lineEnd = ctx.doc.indexOf("\n", at);
      const pos = lineEnd < 0 ? ctx.doc.length : lineEnd;
      const lineStart = ctx.doc.lastIndexOf("\n", pos - 1) + 1;
      const blank = ctx.doc.slice(lineStart, pos).trim() === "";
      return { from: pos, to: pos, lead: blank ? "" : "\n\n" };
    },
    [lastRange, request.fix, turns.length],
  );

  const afterAccept = useCallback(
    async (text: string) => {
      setLint(null);
      setEst(null);
      if (!sql) return;
      // 核对 of what was accepted, and the estimate before anyone runs it.
      void (async () => {
        try {
          const [{ lintStatement, sqlNames }, { dialectOf }] = await Promise.all([import("@/lib/sqlLint"), import("@/lib/sql")]);
          const [schema, prefs] = await Promise.all([
            database ? aiApi.lintSchema(connId, database, sqlNames(text, dialectOf(kind))).catch(() => null) : Promise.resolve(null),
            aiApi.prefs().catch(() => null),
          ]);
          const found = lintStatement(text, 0, {
            dialect: dialectOf(kind),
            tables: schema?.schema.tables ?? [],
            links: schema?.schema.links ?? [],
            sqlMode: schema?.sqlMode ?? null,
            bigTableRows: prefs?.prefs.bigTableRows ?? 100_000,
          });
          setLint({
            danger: found.filter((f) => f.level === "danger").length,
            warn: found.filter((f) => f.level === "warn").length,
            info: found.filter((f) => f.level === "info").length,
          });
        } catch {
          setLint(null);
        }
      })();
      setEst({ cost: null, rows: null, running: true });
      const { dialectOf } = await import("@/lib/sql");
      setEst(await estimate(tabId, text, dialectOf(kind)));
    },
    [connId, database, kind, sql, tabId],
  );

  const run = useCallback(
    async (t: AiTask, q: string) => {
      if (runningId.current) return;
      setPreview(null);
      setEst(null);
      setLint(null);
      let plan: string | undefined;
      if (t === "slow") {
        const ctx = editor()?.aiContext();
        const stmt = ctx?.selection.text.trim()
          ? { sql: ctx.selection.text, from: ctx.selection.from }
          : ctx?.statement
            ? { sql: ctx.statement.text, from: ctx.statement.from }
            : null;
        if (!stmt) {
          setPhase({ kind: "error", error: { kind: "query", message: tr("ai.putCursorStatementWantLook") } });
          return;
        }
        const { dialectOf } = await import("@/lib/sql");
        const dialect = dialectOf(kind);
        // One statement only: EXPLAIN of two would run the second (the backend refuses too).
        const why = notSingle(stmt.sql, dialect);
        if (why) {
          setPhase({ kind: "error", error: { kind: "query", message: why, hint: tr("ai.putCursorOneStatementsSelect") } });
          return;
        }
        let analyze = false;
        if (!prod) {
          const write = writes(stmt.sql, dialect);
          analyze = await confirmAction({
            title: write ? tr("ai.actuallyRunWriteStatement") : tr("ai.actuallyRunMeasure"),
            message: write
              ? tr("ai.statementChangesDataDefaultOnly")
              : tr("ai.defaultOnlyEstimatedPlanShown"),
            detail: stmt.sql,
            confirmLabel: write ? tr("ai.reallyRunRollBack") : tr("ai.runMeasure"),
          });
        }
        setPhase({ kind: "planning", analyze });
        const got = await planText(tabId, stmt, analyze, dialect);
        if ("error" in got) {
          setPhase({ kind: "error", error: got.error });
          return;
        }
        plan = got.text;
      }
      const args = buildArgs(t, q, { plan });
      if (!args || !mounted.current) return;
      const requestId = uid();
      runningId.current = requestId;
      setStreamed("");
      const started = performance.now();
      setNow(started);
      setPhase({ kind: "running", requestId, started });
      editor()?.clearProposal();
      // Also when the editor went away with its suggestion (its onDone never comes then).
      setPending(null);
      try {
        const previewId = previewed.current?.args === JSON.stringify(args) ? previewed.current.id : null;
        const result = await aiApi.run(requestId, args, (e: AiEvent) => {
          if (runningId.current !== requestId) return;
          if (e.type === "sending") {
            setPhase((p) => (p.kind === "running" ? { ...p, source: e.sourceLabel, model: e.model, tables: e.tables } : p));
          } else {
            setStreamed(e.explanation);
            setPhase((p) => (p.kind === "running" && !p.firstAt ? { ...p, firstAt: performance.now() } : p));
          }
        }, previewId);
        if (runningId.current !== requestId) return;
        runningId.current = null;
        setPhase({ kind: "done", result, task: t });
        const answer = result.answer;
        if (!answer || result.refused) return;
        if ((t === "generate" || t === "fix") && answer.sql.trim()) {
          const ed = editor();
          const ctx = ed?.aiContext();
          if (!ed || !ctx) return;
          const place = target(t, ctx);
          const text = answer.sql.trim();
          setPending({ question: q, sql: text });
          await ed.propose({
            from: place.from,
            to: place.to,
            text: place.lead + text,
            onDone: (accepted, range) => {
              setPending(null);
              if (!accepted || !range) return;
              const from = range.from + place.lead.length;
              setLastRange({ from, to: range.to, sql: text });
              if (t === "generate") setTurns((ts) => [...ts, { question: q, sql: text }]);
              void afterAccept(text);
            },
          });
        }
        if (t === "generate") setQuestion("");
      } catch (e) {
        if (runningId.current !== requestId) return;
        runningId.current = null;
        const err = e as DbError;
        if (err.code === "AI_CANCELLED") setPhase({ kind: "idle" });
        else setPhase({ kind: "error", error: err });
      }
    },
    [afterAccept, buildArgs, editor, prod, tabId, target],
  );

  const cancel = useCallback(() => {
    const id = runningId.current;
    if (!id) return;
    runningId.current = null;
    void aiApi.cancel(id);
    setPhase({ kind: "idle" });
  }, []);

  // Unmounted (bar closed, tab closed): a request still on its way is stopped, not left to
  // run with its answer thrown away.
  useEffect(() => {
    mounted.current = true;
    return () => stopOnUnmount({ mounted, runningId }, (id) => void aiApi.cancel(id));
  }, []);

  // A new request (⌘I again, 帮我改, 解释, 为什么慢): focus, or start right away.
  useEffect(() => {
    if (request.task === "generate") {
      requestAnimationFrame(() => input.current?.focus());
      return;
    }
    void run(request.task, "");
    // Only when the request changes.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [request.nonce]);

  const showPreview = async () => {
    setPreviewError(null);
    const args = buildArgs(task, question);
    if (!args) return;
    try {
      const p = await aiApi.preview(args);
      previewed.current = { id: p.id, args: JSON.stringify(args) };
      setPreview(p);
    } catch (e) {
      setPreviewError(e as DbError);
    }
  };

  const running = phase.kind === "running" || phase.kind === "planning";
  const result = phase.kind === "done" ? phase.result : null;

  // A language switch re-mounts the bar: block it while that would lose or re-send something.
  const tabTitle = useTabs((s) => s.tabs.find((t) => t.id === tabId)?.title ?? "");
  useLocalDraft(
    aiBarHoldsWork({ task, running, done: phase.kind === "done", pending: pending !== null, question, turns: turns.length }),
    tr("settings.draftAiBar", { title: tabTitle }),
  );
  const answer = result?.answer ?? null;
  const explanation = phase.kind === "running" ? streamed : (answer?.explanation ?? "");
  const noSource = phase.kind === "error" && (phase.error.code === "AI_NO_SOURCE" || phase.error.code === "AI_LOCAL_ONLY");

  return (
    <div
      className="shrink-0 border-b border-border bg-muted/40 px-2 py-1.5 text-xs"
      onKeyDown={(e) => {
        if (e.key === "Escape") {
          e.preventDefault();
          if (running) cancel();
          else close();
        }
      }}
    >
      <div className="flex items-center gap-1.5">
        <Sparkles className="size-3.5 shrink-0 text-primary" />
        {task === "generate" ? (
          <input
            ref={input}
            value={question}
            onChange={(e) => setQuestion(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.nativeEvent.isComposing && question.trim() && !running) {
                e.preventDefault();
                void run("generate", question.trim());
              }
            }}
            placeholder={
              turns.length > 0
                ? tr("ai.keepRefiningLastVersionE")
                : sql
                  ? tr("ai.whatDoWantFindE")
                  : tr("ai.whatDoWantFindWritten")
            }
            className="h-6 min-w-0 flex-1 rounded-md border border-input-border bg-background px-2 text-[12.5px] outline-none focus:border-primary"
            disabled={running}
            spellCheck={false}
          />
        ) : (
          <span className="flex-1 truncate font-medium">
            AI {TASK_TITLE[task]}
            {task === "fix" && request.fix?.error && (
              <span className="ml-2 font-normal text-muted-foreground">{request.fix.error.split("\n")[0].slice(0, 120)}</span>
            )}
          </span>
        )}
        {turns.length > 0 && task === "generate" && (
          <Button
            size="sm"
            variant="ghost"
            className="h-6 px-1.5 text-xs"
            title={tr("ai.nextSentenceStartsOverInstead")}
            onClick={() => {
              setTurns([]);
              setLastRange(null);
            }}
          >
            {tr("ai.startOverTurns", { turnsCount: turns.length })}</Button>
        )}
        {task === "generate" && !running && (
          <>
            <Button
              size="sm"
              variant="ghost"
              className="h-6 px-1.5 text-xs"
              title={tr("ai.letAIExplainSelectedText")}
              onClick={() => useAiUi.getState().openBar(tabId, "explain")}
            >
              {tr("ai.explainTitle")}</Button>
            {sql && (
              <Button
                size="sm"
                variant="ghost"
                className="h-6 px-1.5 text-xs"
                title={tr("ai.lookPlanFirstThenLet")}
                onClick={() => useAiUi.getState().openBar(tabId, "slow")}
              >
                {tr("ai.whySlow")}</Button>
            )}
          </>
        )}
        {task !== "generate" && !running && (
          <Button size="sm" variant="ghost" className="h-6 px-1.5 text-xs" title={tr("ai.backWhatDoWantFind")} onClick={() => useAiUi.getState().openBar(tabId, "generate")}>
            {tr("ai.writeQuery")}</Button>
        )}
        <Button size="sm" variant="ghost" className="h-6 px-1.5 text-xs" onClick={() => void showPreview()} title={tr("ai.seeEverythingSentAIBefore")}>
          <Eye />
          {tr("ai.previewWhatsSent")}</Button>
        {task !== "generate" && !running && (
          <Button size="sm" variant="ghost" className="h-6 px-1.5 text-xs" onClick={() => void run(task, "")} title={tr("ai.askAgain")}>
            {tr("ai.askAgainTitle")}</Button>
        )}
        {running ? (
          <Button size="sm" variant="secondary" className="h-6 px-2 text-xs" onClick={cancel} title={tr("ai.cancelRequestEsc")}>
            <Square className="fill-current text-destructive" />
            {tr("tabs.cancel")}</Button>
        ) : (
          <Button size="sm" variant="ghost" className="h-6 w-6 p-0" onClick={close} title={tr("conn.closeEsc")}>
            <X />
          </Button>
        )}
      </div>

      {(running || phase.kind !== "idle") && (
        <div className="mt-1.5 flex flex-col gap-1 pl-5">
          {phase.kind === "planning" && (
            <div className="flex items-center gap-1.5 text-muted-foreground">
              <Loader2 className="size-3 animate-spin" />
              {phase.analyze ? tr("ai.runningMeasuringPlan") : tr("ai.gettingPlanEstimateNotRun")}
            </div>
          )}
          {phase.kind === "running" && (
            <div className="flex items-center gap-1.5 text-muted-foreground tabular-nums">
              <Loader2 className="size-3 animate-spin" />
              {phase.source ? tr("ai.waiting", { source: phase.source, modelText: phase.model ? tr("ai.modelInParens", { model: phase.model }) : "" }) : tr("ai.pickingRelatedTables")}
              <span>· {seconds(now - phase.started)}</span>
              {phase.firstAt && <span>{tr("ai.firstToken", { seconds: seconds(phase.firstAt - phase.started) })}</span>}
              {phase.tables && phase.tables.length > 0 && (
                <span className="truncate text-faint-foreground" title={phase.tables.join(tr("common.listSep"))}>
                  {tr("ai.usingTables", { tablesCount: phase.tables.length, tables: phase.tables.slice(0, 6).join(tr("common.listSep")), ellipsis: phase.tables.length > 6 ? "…" : "" })}
                </span>
              )}
            </div>
          )}
          {explanation && <p className="selectable text-[12.5px] leading-relaxed whitespace-pre-wrap text-foreground">{explanation}</p>}
          {result?.refused && (
            <p className="text-destructive">
              {tr("ai.aiDeclinedAnswerRequestTry", { refusedText: result.refused !== "refusal" ? tr("ai.colonRefused", { refused: result.refused }) : "" })}</p>
          )}
          {answer && answer.assumptions.length > 0 && (
            <div className="text-muted-foreground">
              <span className="font-medium text-foreground">{tr("ai.assumptions")}</span>
              <ul className="mt-0.5 list-disc pl-4">
                {answer.assumptions.map((a, i) => (
                  <li key={i} className="selectable">
                    {a}
                  </li>
                ))}
              </ul>
            </div>
          )}
          {phase.kind === "done" && phase.task === "slow" && answer?.sql.trim() && (
            <div className="rounded-md border border-border bg-background">
              <div className="flex items-center gap-1 border-b border-border px-2 py-0.5 text-muted-foreground">
                <FileCode2 className="size-3" />
                {tr("ai.suggestedIndexesPreviewOnlyNot")}<Button
                  size="sm"
                  variant="ghost"
                  className="ml-auto h-5 px-1.5 text-xs"
                  onClick={() => void writeText(answer.sql.trim())}
                  title={tr("ai.copyClipboard")}
                >
                  <Copy />
                  {tr("common.copy")}</Button>
                <Button
                  size="sm"
                  variant="ghost"
                  className="h-5 px-1.5 text-xs"
                  title={tr("ai.putEditorSuggestionChangesOnly")}
                  onClick={() => {
                    const ed = editor();
                    const ctx = ed?.aiContext();
                    if (!ed || !ctx) return;
                    const end = ctx.doc.length;
                    void ed.propose({ from: end, to: end, text: `${ctx.doc.trim() ? "\n\n" : ""}${answer.sql.trim()}` });
                  }}
                >
                  {tr("ai.putEditor")}</Button>
              </div>
              <pre className="selectable max-h-40 overflow-auto px-2 py-1 font-mono text-[11.5px] whitespace-pre-wrap">{answer.sql.trim()}</pre>
            </div>
          )}
          {pending && (
            <div className="text-muted-foreground">
              {tr("ai.suggestionEditorGreenNewRed")}<b className="text-foreground">{tr("notes.accept")}</b> {tr("ai.applyRunYourself")}</div>
          )}
          {(est || lint) && (
            <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-muted-foreground">
              {est?.running && (
                <span className="flex items-center gap-1">
                  <Loader2 className="size-3 animate-spin" /> {tr("ai.estimatingEXPLAINNotRun")}</span>
              )}
              {est && !est.running && !est.error && (est.cost !== null || est.rows !== null) && (
                <span className="flex items-center gap-1" title={tr("ai.explainEstimateStatementDidntRun")}>
                  <Gauge className="size-3" />
                  {tr("ai.estimate", { cost: est.cost !== null ? tr("ai.cost", { cost: formatCount(Math.round(est.cost)) }) : "", commaSep: est.cost !== null && est.rows !== null ? tr("common.commaSep") : "", aboutRows: est.rows !== null ? tr("ai.aboutRows", { rows: formatCount(est.rows) }) : "" })}
                </span>
              )}
              {est?.error && <span title={est.error.message}>{tr("ai.noEstimate", { message: est.error.message.slice(0, 80) })}</span>}
              {lint && (
                <button
                  className={cn(
                    "flex items-center gap-1 hover:underline",
                    lint.danger ? "text-destructive" : lint.warn ? "text-warning" : "",
                  )}
                  onClick={() => useAiUi.getState().openCheck(tabId)}
                  title={tr("ai.openCheckPanel")}
                >
                  <ListChecks className="size-3" />
                  {lint.danger + lint.warn + lint.info === 0
                    ? tr("ai.checkNoProblemsFound")
                    : tr("ai.check", { list: [lint.danger && tr("ai.danger", { danger: lint.danger }), lint.warn && tr("ai.warning", { warn: lint.warn }), lint.info && tr("ai.info", { info: lint.info })]
                        .filter(Boolean)
                        .join(tr("common.listSep")) })}
                </button>
              )}
            </div>
          )}
          {result && (
            <div className="text-faint-foreground tabular-nums">
              {tr("ai.firstTokenTotalTokens", { sourceLabel: result.sourceLabel, model: result.model ? ` · ${result.model}` : "", firstMs: seconds(result.firstMs), totalMs: seconds(result.totalMs), inputTokens: result.usage.inputTokens !== null &&
                tr("ai.in", { inputTokens: formatCount(result.usage.inputTokens + (result.usage.cacheReadTokens ?? 0) + (result.usage.cacheWriteTokens ?? 0)) }), cached: result.usage.cacheReadTokens ? tr("ai.cached", { cacheReadTokens: formatCount(result.usage.cacheReadTokens) }) : "", outputTokens: result.usage.outputTokens !== null && tr("ai.out", { outputTokens: formatCount(result.usage.outputTokens) }), tablesCount: result.tables.length > 0 && tr("ai.tables", { tablesCount: result.tables.length }) })}
            </div>
          )}
          {phase.kind === "error" && (
            <div className="text-destructive">
              <span className="selectable">{phase.error.message}</span>
              {phase.error.hint && <span className="ml-1 text-muted-foreground">{phase.error.hint}</span>}
              {noSource && (
                <Button size="sm" variant="secondary" className="ml-2 h-5 px-2 text-xs" onClick={() => useUi.getState().openSettings("ai")}>
                  <Settings />
                  {tr("ai.setUpAISource")}</Button>
              )}
            </div>
          )}
        </div>
      )}

      <Dialog open={!!preview || !!previewError} onOpenChange={(o) => !o && (setPreview(null), setPreviewError(null))}>
        <DialogContent className="flex max-h-[85vh] w-[760px] max-w-[92vw] flex-col">
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2">
              {tr("ai.previewWhatsSent")}{preview?.production && <ProdBadge />}
            </DialogTitle>
            <DialogDescription>
              {preview
                ? tr("ai.tablesBelowEverythingSentConnection", { sourceLabel: preview.sourceLabel, modelText: preview.model ? tr("ai.modelInParens", { model: preview.model }) : "", SEND_LABELS: SEND_LABELS[preview.send], tablesCount: preview.tables.length, samplesTables: preview.sampleTables ? tr("ai.samplesTables", { sampleTables: preview.sampleTables }) : "" })
                : ""}
            </DialogDescription>
          </DialogHeader>
          {previewError && (
            <div className="mx-5 mb-4 text-xs text-destructive">
              {previewError.message}
              {previewError.hint && <span className="ml-1 text-muted-foreground">{previewError.hint}</span>}
            </div>
          )}
          {preview && (
            <div className="flex min-h-0 flex-1 flex-col gap-2 px-5 pb-5">
              {Object.keys(preview.reasons).length > 0 && (
                <div className="max-h-24 shrink-0 overflow-auto text-xs text-muted-foreground">
                  {Object.entries(preview.reasons).map(([t, r]) => (
                    <div key={t}>
                      {trx("ai.titleColonReason", { title: <span className="font-mono text-foreground">{t}</span>, r })}
                    </div>
                  ))}
                </div>
              )}
              <pre className="selectable min-h-0 flex-1 overflow-auto rounded-md border border-border bg-muted px-3 py-2 font-mono text-[11.5px] whitespace-pre-wrap">
                {preview.text}
              </pre>
            </div>
          )}
        </DialogContent>
      </Dialog>
    </div>
  );
}
