import { AlertTriangle, Bot, Loader2, PencilLine, RotateCcw } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { Button } from "@/components/ui/button";
import { BackupLines } from "@/components/ui/confirm";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { HOLD_APPROVAL_MS, useJustShown } from "@/hooks/useClickHold";
import { agentApi, type ApprovalView, type Estimate } from "@/lib/agent";
import { countdown, undoText } from "@/lib/agentText";
import { toDbError } from "@/lib/api";
import { backupApi, type BackupPlan, type Choice, lostLine, planLines, routinesLine } from "@/lib/backup";
import { ENVIRONMENTS } from "@/lib/colors";
import { dialectOf, lineEnds } from "@/lib/sql";
import { findDangers } from "@/lib/sqlDanger";
import { cn, formatCount } from "@/lib/utils";
import { useAgent } from "@/stores/agent";
import { tr, trx } from "@/i18n";

function estimateText(e: Estimate, kind: ApprovalView["kind"]): string {
  if (kind === "redis") {
    if (e.keys.length === 0) return e.note ?? tr("agent.doesntChangeExistingKeys");
    return tr("agent.changesKeys", { keysCount: formatCount(e.keys.length) });
  }
  if (e.rows !== null) {
    const rows = formatCount(e.rows);
    return kind === "mongodb" ? tr("agent.estimatedAffectDocs", { rows }) : tr("agent.estimatedAffectRows", { rows });
  }
  return e.note ?? tr("agent.noEstimate");
}

/**
 * The approval window for an agent's `request_write`: what it wants to run and why, what it
 * would change (a dry run rolled back, a count, the keys), approve / edit then approve / reject
 * (with a reason the agent is told). Unanswered for 2 minutes = rejected (the backend decides;
 * the countdown only shows it). Dangerous statements are asked about once more, as in the
 * query tab. One at a time; the others wait in line.
 */
export default function ApprovalDialog() {
  const approvals = useAgent((s) => s.approvals);
  const current = approvals[0] ?? null;
  const [text, setText] = useState("");
  const [editing, setEditing] = useState(false);
  // The estimate and the text it is for (editing makes it stale until 重新预估).
  const [est, setEst] = useState<{ text: string; value: Estimate } | null>(null);
  const [estimating, setEstimating] = useState(false);
  const [estimateError, setEstimateError] = useState<string | null>(null);
  const [reason, setReason] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [now, setNow] = useState(() => Date.now());
  const rejectRef = useRef<HTMLButtonElement>(null);
  const id = current?.id;
  // 1.12.0: the backup that runs after approval, and the owner's choice about it.
  const [backupPlan, setBackupPlan] = useState<BackupPlan | null>(null);
  const [backupChoice, setBackupChoice] = useState<Choice | null>(null);
  // The next request takes the place of the one just answered, with 批准 where it was: the second
  // click of a double-click, or a click or key press as the window pops up, would approve it
  // unread. So 批准 is disabled for a second after a request is shown, from its first render.
  const justShown = useJustShown(id, HOLD_APPROVAL_MS);
  // The request this one took the place of in the open window (none after the window was
  // closed), and whether it was answered here: said at the top, or a double-click's second click,
  // now on a grey 批准, looks missed and is made again a second later, still unread.
  const [answeredId, setAnsweredId] = useState<number | null>(null);
  const [follows, setFollows] = useState<{ id: number | undefined; after: "answered" | "ended" | null }>({ id, after: null });
  let after = follows.after;
  if (follows.id !== id) {
    after = follows.id === undefined || id === undefined ? null : answeredId === follows.id ? "answered" : "ended";
    setFollows({ id, after });
  }

  useEffect(() => {
    setBackupPlan(null);
    setBackupChoice(null);
    if (id === undefined) return;
    let live = true;
    // The plan is made while the estimate runs; asked again once if it isn't there yet.
    const load = (again: boolean) =>
      backupApi.agentPlan(id).then(
        (p) => {
          if (!live) return;
          if (p) setBackupPlan(p);
          else if (again) window.setTimeout(() => load(false), 1500);
        },
        () => {},
      );
    void load(true);
    return () => {
      live = false;
    };
  }, [id]);

  useEffect(() => {
    if (!current) return;
    setText(current.statement);
    setEditing(false);
    setEst({ text: current.statement, value: current.estimate });
    setEstimateError(null);
    setReason("");
    setError(null);
    setBusy(false);
    requestAnimationFrame(() => rejectRef.current?.focus());
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [id]);

  useEffect(() => {
    if (id === undefined) return;
    const t = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(t);
  }, [id]);

  if (!current) return null;
  // 2.0.0: a dropped database holds what no backup can hold yet (MariaDB's system-versioned
  // tables and sequences): approved only with "run anyway" (the rest backed up) or "no backup"
  // chosen, as a plan that needs a decision; the backend refuses it otherwise.
  const lost = !!lostLine(backupPlan);
  const backupShown = !!backupPlan && backupPlan.enabled && (backupPlan.mode !== "none" || lost);
  const backupBlocked = backupShown && (!!backupPlan?.needsDecision || lost) && backupChoice === null;
  const edited = text.trim() !== current.statement.trim() && text.trim() !== "";
  const stale = !!est && est.text.trim() !== text.trim() && text.trim() !== "";
  const left = current.expiresAt - now;

  const reestimate = async () => {
    setEstimating(true);
    try {
      setEst({ text, value: await agentApi.estimate(current.id, text) });
      setEstimateError(null);
    } catch (e) {
      setEstimateError(toDbError(e).message);
    } finally {
      setEstimating(false);
    }
  };

  const answer = async (approve: boolean) => {
    setBusy(true);
    setError(null);
    try {
      if (approve) {
        const statement = edited ? text : current.statement;
        // Dangerous statements: the same second question as the query tab.
        if (current.kind === "mongodb" || current.kind === "redis") {
          // An edited statement is checked again (the backend parses it once more on approve).
          const danger = edited ? ((await agentApi.estimate(current.id, statement)).danger ?? null) : current.danger;
          if (danger) {
            const { confirmDangerousCommand } = await import("@/components/run/runCheck");
            const ok = await confirmDangerousCommand({
              prod: current.environment === "prod",
              message: tr("agent.agentRequestedDangerousOperationCant", { commandWord: current.kind === "redis" ? tr("agent.commandWord") : tr("agent.statementWord") }),
              items: [{ text: statement, notes: [danger] }],
            });
            if (!ok) return;
          }
        } else {
          const dialect = dialectOf(current.kind);
          const dangers = findDangers([{ sql: statement }], dialect);
          if (dangers.length > 0) {
            const { confirmDangers } = await import("@/components/run/runCheck");
            const ok = await confirmDangers(
              { connId: current.connId, database: current.database, kind: current.kind, prod: current.environment === "prod" },
              dangers,
              1,
            );
            if (!ok) return;
          }
        }
        setAnsweredId(current.id);
        await agentApi.answer(current.id, { action: "approve", statement: edited ? text : null }, backupShown ? backupChoice : null);
      } else {
        setAnsweredId(current.id);
        await agentApi.answer(current.id, { action: "reject", reason: reason.trim() || null });
      }
      // The window closes on the backend's `closed` event; drop it now in case that raced.
      useAgent.setState((s) => ({ approvals: s.approvals.filter((a) => a.id !== current.id) }));
    } catch (e) {
      setAnsweredId(null);
      setError(toDbError(e).message);
    } finally {
      setBusy(false);
    }
  };

  const env = ENVIRONMENTS.find((e) => e.key === current.environment);
  const shown = est?.value ?? current.estimate;
  return (
    <Dialog open onOpenChange={(o) => !o && !busy && void answer(false)}>
      <DialogContent
        className="flex max-h-[86vh] max-w-[680px] flex-col"
        hideClose
        onOpenAutoFocus={(e) => e.preventDefault()}
        onInteractOutside={(e) => e.preventDefault()}
      >
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <Bot className="size-4 text-primary" />
            {tr("agent.aiAgentRequestsWrite")}<span className={cn("ml-auto font-normal tabular-nums text-[12px]", left < 30_000 ? "text-destructive" : "text-muted-foreground")} title={tr("agent.countsRejectedIfNotAnswered", { expiresAt: countdown(current.expiresAt, current.createdAt) })}>
              {tr("agent.rejectedAutomatically", { expiresAt: countdown(current.expiresAt, now) })}</span>
          </DialogTitle>
          {after && (
            <div role="status" className="rounded-md bg-warning/15 px-2.5 py-1 text-[12.5px] font-medium text-warning">
              {after === "answered" ? tr("agent.nextAfterAnswered") : tr("agent.nextAfterEnded")}
            </div>
          )}
          <DialogDescription className="text-[12.5px] leading-relaxed text-foreground/80">
            {trx("agent.wantsToRun", {
              client: <span className="font-medium">{current.client}</span>,
              conn: (
                <span className="inline-flex items-center gap-1 font-medium">
              {current.connName}
              {env && current.environment !== "dev" && (
                <span className={cn("rounded-[3px] px-1 text-[10.5px] font-normal", current.environment === "prod" ? "bg-destructive/15 text-destructive" : "bg-warning/15 text-warning")}>
                  {env.name}
                </span>
              )}
            </span>
              ),
              db: current.database ? tr("agent.onDatabase", { database: current.database }) : "",
              what: current.kind === "redis" ? tr("agent.commandWord") : tr("agent.statementWord"),
            })}
            {approvals.length > 1 && <span className="text-muted-foreground">{tr("agent.moreWaiting", { approvalsCount: approvals.length - 1 })}</span>}
          </DialogDescription>
        </DialogHeader>

        <div className="mx-5 mb-3 flex min-h-0 flex-col gap-3 overflow-auto">
          <section>
            <div className="mb-1 text-[11.5px] text-muted-foreground">{tr("agent.agentsReasonOwnWordsNot")}</div>
            <div className="selectable rounded-md border border-border bg-muted/50 px-2.5 py-1.5 text-[12.5px] whitespace-pre-wrap">{current.reason || tr("agent.noExplanation")}</div>
          </section>

          <section>
            <div className="mb-1 flex items-center gap-2 text-[11.5px] text-muted-foreground">
              {editing ? tr("agent.editThenApproveAgentTold") : current.kind === "redis" ? tr("status.command") : tr("tabs.statement")}
              {!editing ? (
                <button className="ml-auto flex items-center gap-1 text-primary hover:underline" onClick={() => setEditing(true)}>
                  <PencilLine className="size-3" />
                  {tr("agent.edit")}</button>
              ) : (
                edited && (
                  <button
                    className="ml-auto flex items-center gap-1 text-primary hover:underline"
                    onClick={() => {
                      setText(current.statement);
                      setEst({ text: current.statement, value: current.estimate });
                      setEstimateError(null);
                    }}
                  >
                    <RotateCcw className="size-3" />
                    {tr("agent.restoreOriginal")}</button>
                )
              )}
            </div>
            {editing ? (
              <textarea
                className="h-32 w-full resize-y rounded-md border border-input-border bg-input px-2.5 py-1.5 font-mono text-[12px] outline-none focus-visible:ring-2 focus-visible:ring-ring/40"
                value={text}
                spellCheck={false}
                autoFocus
                aria-label={tr("agent.statementRun")}
                onChange={(e) => setText(e.target.value)}
              />
            ) : (
              <pre className="selectable max-h-48 overflow-auto rounded-md border border-border bg-muted px-2.5 py-1.5 font-mono text-[12px] whitespace-pre-wrap break-all">{lineEnds(current.statement)}</pre>
            )}
          </section>

          <section className={cn("rounded-md border px-2.5 py-2 text-[12.5px]", stale ? "border-border text-muted-foreground" : "border-primary/30 bg-primary/5")}>
            <div className="flex items-center gap-2">
              <span className="font-medium">{stale ? tr("agent.editedStatementHasNoEstimate") : estimateText(shown, current.kind)}</span>
              {edited && (
                <Button size="sm" variant="secondary" className="ml-auto h-6 text-[11.5px]" disabled={estimating} onClick={() => void reestimate()}>
                  {estimating && <Loader2 className="animate-spin" />}
                  {tr("agent.estimateAgain")}</Button>
              )}
            </div>
            {!stale && shown.dryRun && (
              <div className="mt-0.5 text-[11.5px] text-muted-foreground">{tr("agent.dryRunTransactionRolledBack")}</div>
            )}
            {!stale && shown.note && shown.rows !== null && !shown.dryRun && <div className="mt-0.5 text-[11.5px] text-muted-foreground">{shown.note}</div>}
            {!stale && shown.keys.length > 0 && (
              <div className="selectable mt-1 max-h-20 overflow-auto font-mono text-[11px] text-muted-foreground">{shown.keys.slice(0, 50).join("  ")}{shown.keys.length > 50 ? " …" : ""}</div>
            )}
            {estimateError && <div className="mt-1 text-[11.5px] text-destructive">{estimateError}</div>}
          </section>

          {backupPlan && (
            <section className="flex flex-col gap-1.5 text-[12px]">
              {/* The choice is made below, here and now: no line says it is asked when it runs. */}
              <BackupLines lines={backupLines(backupPlan, current.kind, current.statement, backupShown && (!!backupPlan.needsDecision || lost))} />
              {backupShown &&
                (backupPlan.needsDecision || lost ? (
                  <div className="flex flex-wrap gap-x-4 gap-y-1 pl-5">
                    {/* Over the limit as well: only "no backup" (the line above says why). */}
                    {lost && !backupPlan.needsDecision && (
                      <label className="flex items-center gap-1.5">
                        <input type="radio" className="accent-primary" checked={backupChoice === "acceptLost"} onChange={() => setBackupChoice("acceptLost")} />
                        {tr("backup.runAnywayLost")}
                      </label>
                    )}
                    {!lost && backupPlan.rowsAvailable && (
                      <label className="flex items-center gap-1.5">
                        <input type="radio" className="accent-primary" checked={backupChoice === "rowsOnly"} onChange={() => setBackupChoice("rowsOnly")} />
                        {tr("backup.rowsOnly")}
                      </label>
                    )}
                    <label className="flex items-center gap-1.5">
                      <input type="radio" className="accent-primary" checked={backupChoice === "skip"} onChange={() => setBackupChoice("skip")} />
                      {tr("backup.agentSkip")}
                    </label>
                  </div>
                ) : (
                  <label className="flex items-center gap-1.5 pl-5 text-muted-foreground">
                    <input type="checkbox" className="size-3.5 accent-primary" checked={backupChoice === "skip"} onChange={(e) => setBackupChoice(e.target.checked ? "skip" : null)} />
                    {tr("backup.agentSkip")}
                  </label>
                ))}
            </section>
          )}

          {current.danger && !edited && (
            <div className="flex items-start gap-1.5 rounded-md border border-destructive/40 bg-destructive/8 px-2.5 py-1.5 text-[12px] text-destructive">
              <AlertTriangle className="mt-px size-3.5 shrink-0" />
              <span>{tr("agent.youllAskedAgainWhenApproving", { danger: current.danger })}</span>
            </div>
          )}

          <section>
            <label className="mb-1 block text-[11.5px] text-muted-foreground" htmlFor="agent-reject-reason">
              {tr("agent.reasonRejectingOptionalAgentTold")}</label>
            <Input id="agent-reject-reason" value={reason} placeholder={tr("agent.eGOnlyChangeRow")} onChange={(e) => setReason(e.target.value)} />
          </section>
          {error && <div className="text-[12px] text-destructive">{error}</div>}
        </div>

        <DialogFooter>
          {/* Follows the estimate shown; an edited statement isn't promised anything until estimated again. */}
          <span className="mr-auto text-[11.5px] text-muted-foreground">{undoText(stale ? null : shown.undo)}</span>
          <Button ref={rejectRef} variant="secondary" disabled={busy} onClick={() => void answer(false)}>
            {tr("agent.deny")}</Button>
          <Button disabled={busy || justShown || (edited && estimating) || backupBlocked} onClick={() => void answer(true)}>
            {busy && <Loader2 className="animate-spin" />}
            {edited ? tr("agent.approveEdits") : tr("agent.approveTitle")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

/** The plan's lines; a dropped schema or database also says what it holds besides its tables
 *  isn't in the backup (as the query tab's confirmation does). */
function backupLines(plan: BackupPlan, kind: ApprovalView["kind"], statement: string, chooseBelow: boolean) {
  const lines = planLines([plan], { chooseBelow });
  const drops = kind !== "mongodb" && kind !== "redis" && findDangers([{ sql: statement }], dialectOf(kind)).some((d) => d.why === "dropSchema" || d.why === "dropDatabase");
  const routines = drops ? routinesLine(plan, kind) : null;
  return routines ? [...lines, routines] : lines;
}
