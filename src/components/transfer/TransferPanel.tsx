// Running and finished transfers, bottom right; the question a failing SQL file statement asks.
import {
  AlertTriangle,
  CheckCircle2,
  Database,
  Download,
  FileCode2,
  FolderSearch,
  Loader2,
  Sparkles,
  Square,
  Upload,
  X,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { heldClick, heldPress, HOLD_DIALOG_MS, useClickHold, useHoldAfterRun } from "@/hooks/useClickHold";
import { decisionText, namesTable, namesText, partBatchText, planOf, sourceText } from "@/lib/backup";
import { type Decision, type Question, type Summary, transferApi } from "@/lib/transfer";
import { basename, cn, formatBytes, formatCount, formatDuration, formatTime, tookInline } from "@/lib/utils";
import { type JobEntry, jobRunning, useTransfers } from "@/stores/transfers";
import { tr, trx } from "@/i18n";

const ICONS = { export: Download, import: Upload, dump: Database, sqlFile: FileCode2, datagen: Sparkles } as const;

export function TransferPanel() {
  const jobs = useTransfers((s) => s.jobs);
  if (jobs.length === 0) return null;
  const finished = jobs.filter((j) => !jobRunning(j)).length;
  return (
    <div className="pointer-events-none fixed right-3 bottom-9 z-40 flex w-[360px] flex-col items-stretch gap-2">
      {finished > 1 && (
        <button
          type="button"
          onClick={() => useTransfers.getState().clearFinished()}
          className="pointer-events-auto self-end rounded-full border border-border bg-popover px-2.5 py-0.5 text-[11.5px] text-muted-foreground shadow-popover hover:text-foreground"
        >
          {tr("transfer.clearFinished", { finished })}</button>
      )}
      {jobs.slice(-4).map((j) => (
        <JobCard key={j.id} job={j} />
      ))}
    </div>
  );
}

function useNow(active: boolean) {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    if (!active) return;
    const t = window.setInterval(() => setNow(Date.now()), 500);
    return () => window.clearInterval(t);
  }, [active]);
  return now;
}

function verb(j: JobEntry) {
  switch (j.kind) {
    case "export":
      return tr("transfer.exported");
    case "import":
      return tr("transfer.imported");
    case "dump":
      return tr("transfer.dumped");
    case "sqlFile":
      return tr("transfer.ran");
    case "datagen":
      return tr("transfer.generated");
  }
}

/** The headline of a Redis import or test data run whose keys didn't all go in: written (or none
 *  at all, not read as done), skipped because they were there, then after the time the keys not
 *  written, maybe written in part and gone. After the time: "…, 2 keys may be only partly written
 *  in 1.2 s" would read as if they were written in that time. None at all: English says the time
 *  first ("No keys were imported in under 1 s" read as none in under a second). */
function KeysWrong({ job, summary: s, unit }: { job: JobEntry; summary: Summary; unit: (n: number) => string }) {
  const gen = job.kind === "datagen";
  const [failed, partly, lost] = [s.failed ?? 0, s.partly ?? 0, s.lost ?? 0];
  const skipped = s.skipped > 0 && <span className="text-warning">{tr("transfer.skippedShort", { skipped: formatCount(s.skipped) })}</span>;
  const took = <span className="text-muted-foreground">{tookInline(s.elapsedMs)}</span>;
  return (
    <span>
      {s.rows === 0 ? (
        trx(gen ? "transfer.noKeysGenerated" : "transfer.noKeysImported", { skipped, took })
      ) : (
        <>
          {trx("transfer.jobDoneRows", { job: verb(job), rows: <b className="font-semibold tabular-nums">{formatCount(s.rows)}</b>, unit: unit(s.rows) })}
          {skipped}
          {took}
        </>
      )}
      {failed > 0 && <span className="text-warning">{tr(gen ? "transfer.failedGenerated" : "transfer.failedImported", { failed: formatCount(failed) })}</span>}
      {partly > 0 && <span className="text-warning">{tr("transfer.partlyShort", { partly: formatCount(partly) })}</span>}
      {lost > 0 && <span className="text-warning">{tr("transfer.lostShort", { lost: formatCount(lost) })}</span>}
    </span>
  );
}

function JobCard({ job }: { job: JobEntry }) {
  const { cancel, dismiss } = useTransfers.getState();
  const running = jobRunning(job);
  // The close button comes back where Stop was: a second click meant for Stop doesn't close the
  // card before what it says about the stop is read.
  const closeHold = useHoldAfterRun(running);
  const now = useNow(running);
  const p = job.progress;
  const Icon = ICONS[job.kind];
  const elapsed = (job.done?.summary?.elapsedMs ?? 0) || (running ? now - job.startedAt : 0);

  // Fraction done: bytes of the input (imports, SQL files), rows or tables (exports).
  let fraction: number | null = null;
  if (p) {
    if (p.totalBytes && p.totalBytes > 0 && (job.kind === "import" || job.kind === "sqlFile")) fraction = p.bytes / p.totalBytes;
    else if (p.totalRows && p.totalRows > 0) fraction = p.rows / p.totalRows;
    else if (p.itemsTotal > 1) fraction = p.itemsDone / p.itemsTotal;
  }
  if (fraction !== null) fraction = Math.max(0, Math.min(1, fraction));

  // Singular or plural by the count (not "1 statements").
  const unit = (n: number) =>
    job.keys ? tr("transfer.keysCount", { count: n }) : (job.unit ?? (job.kind === "sqlFile" ? tr("transfer.statementsCount", { count: n }) : tr("transfer.rowsCount", { count: n })));
  const done = job.done;
  // Redis keys not written, maybe written in part, or gone: not a success to show in green.
  const wrong = (done?.summary?.failed ?? 0) + (done?.summary?.partly ?? 0) + (done?.summary?.lost ?? 0);
  // A stopped job isn't a failed one: what comes with the stop is said under "Stopped" (a SQL
  // file: the old table may be gone, what the backups did by then).
  const error = job.startError ?? (done?.cancelled ? null : done?.error) ?? null;
  const stopSaid = done?.cancelled ? done.error : null;
  const notesSaid: unknown = stopSaid?.data?.notes;
  const stopNotes = Array.isArray(notesSaid) ? notesSaid.filter((n): n is string => typeof n === "string") : [];
  // A Redis write whose connection dropped in the middle of a batch: what may have become of it.
  const partBatch = error && partBatchText(error, job.kind === "datagen" ? "datagen" : "import");
  // Keys an import left gone: the backup made before it has their old values.
  const before = done?.summary?.before;
  const gone = job.kind === "import" && (done?.summary?.lost ?? 0) > 0 && before ? tr("transfer.keysGoneBackup", { time: formatTime(before.createdMs, true), name: sourceText(before) }) : null;
  const files = done?.summary?.files ?? [];
  const revealPath = files[0] ?? (job.kind === "export" || job.kind === "dump" ? job.path : null);

  return (
    <div
      className="pointer-events-auto rounded-lg border border-border-strong bg-popover px-3 py-2.5 text-popover-foreground shadow-popover animate-[slide-up_140ms_ease-out]"
      role="status"
    >
      <div className="flex items-start gap-2">
        <span
          className={cn(
            "mt-px flex size-5 shrink-0 items-center justify-center rounded-md",
            error ? "bg-destructive/12 text-destructive" : done?.ok ? (wrong > 0 ? "bg-warning/12 text-warning" : "bg-success/12 text-success") : "bg-primary/12 text-primary",
          )}
        >
          {error || (done?.ok && wrong > 0) ? (
            <AlertTriangle className="size-3.5" />
          ) : done?.ok ? (
            <CheckCircle2 className="size-3.5" />
          ) : (
            <Icon className="size-3.5" />
          )}
        </span>
        <div className="min-w-0 flex-1">
          <div className="truncate text-[13px] font-medium" title={job.title}>
            {job.title}
          </div>
          <div className="truncate text-[11.5px] text-muted-foreground" title={job.path}>
            {[job.connName, job.path && basename(job.path)].filter(Boolean).join(" · ")}
          </div>
        </div>
        {running ? (
          <Button
            key="stop"
            variant="ghost"
            size="sm"
            className="-mr-1 h-6 px-1.5 text-[12px]"
            disabled={job.cancelling || job.id.startsWith("local-")}
            onClick={() => cancel(job.id)}
            title={job.kind === "import" && !job.cancelNote ? tr("transfer.stopRoll") : tr("tabs.stop")}
          >
            {job.cancelling ? <Loader2 className="animate-spin" /> : <Square className="size-3 fill-current" />}
            {tr("tabs.stop")}</Button>
        ) : (
          <button
            key="close"
            type="button"
            title={tr("common.close")}
            onMouseDown={(e) => heldPress(closeHold, e)}
            onClick={(e) => !heldClick(closeHold, e) && dismiss(job.id)}
            className="-mr-1 rounded p-0.5 text-muted-foreground hover:bg-hover hover:text-foreground"
          >
            <X className="size-3.5" />
          </button>
        )}
      </div>

      {running && (
        <div className="mt-2">
          <div className="relative h-1.5 overflow-hidden rounded-full bg-muted">
            {fraction !== null ? (
              <div className="h-full rounded-full bg-primary transition-[width] duration-200" style={{ width: `${fraction * 100}%` }} />
            ) : (
              <div className="progress-indeterminate absolute inset-y-0 w-2/5 rounded-full bg-primary/70" />
            )}
          </div>
          <div className="mt-1.5 flex items-center gap-2 text-[11.5px] text-muted-foreground tabular-nums">
            <span className="min-w-0 flex-1 truncate">
              {job.cancelling ? tr("transfer.stopping") : p?.stage || tr("transfer.preparing")}
            </span>
            {p && p.rows > 0 && (
              <span>
                {formatCount(p.rows)} {unit(p.rows)}
              </span>
            )}
            {p && (p.skipped ?? 0) > 0 && <span className="text-warning">{tr("transfer.errorsSkipped", { errors: formatCount(p.skipped ?? 0) })}</span>}
            {p && p.errors > 0 && (
              <span className="text-warning">{tr(job.keys ? "transfer.keysFailedRunning" : "transfer.errorsSkipped", { errors: formatCount(p.errors) })}</span>
            )}
            {p?.totalBytes ? (
              <span>
                {formatBytes(p.bytes)} / {formatBytes(p.totalBytes)}
              </span>
            ) : null}
            <span>{formatDuration(elapsed)}</span>
          </div>
        </div>
      )}

      {!running && (
        <div className="mt-1.5 flex flex-col gap-1 text-[12px]">
          {done?.cancelled ? (
            <span className="text-muted-foreground">
              {tr("transfer.stopped", { cancelNote: job.cancelNote
                ? job.cancelNote.replace("{rows}", formatCount(p?.rows ?? 0))
                : job.kind === "import"
                ? tr("transfer.rolledBackTableDidntChange")
                : job.kind === "export" || job.kind === "dump"
                  ? tr("transfer.unfinishedFileWasDeleted")
                  : tr("transfer.statementsAlreadyRunArentUndone") })}
              {stopSaid?.hint && <span className="selectable mt-0.5 block">{stopSaid.hint}</span>}
              {stopNotes.map((n) => (
                <span key={n} className="mt-0.5 block text-[11.5px]">
                  {n}
                </span>
              ))}
            </span>
          ) : error ? (
            <div className="selectable flex flex-col gap-0.5">
              <span className="text-destructive break-words">{error.message}</span>
              {error.hint && <span className="text-muted-foreground">{error.hint}</span>}
              {partBatch && <span className="text-warning">{partBatch}</span>}
            </div>
          ) : done?.summary && wrong > 0 ? (
            <>
              <KeysWrong job={job} summary={done.summary} unit={unit} />
              {done.summary.notes.map((n) => (
                <span key={n} className="text-[11.5px] text-muted-foreground">
                  {n}
                </span>
              ))}
              {gone && <span className="text-[11.5px] text-warning">{gone}</span>}
            </>
          ) : done?.summary ? (
            <>
              <span>
                {trx("transfer.jobDoneRows", { job: verb(job), rows: <b className="font-semibold tabular-nums">{formatCount(done.summary.rows)}</b>, unit: unit(done.summary.rows) })}
                {done.summary.skipped > 0 && (
                  <span className="text-warning">
                    {tr("transfer.skippedSkipped", { skipped: formatCount(done.summary.skipped), unit: unit(done.summary.skipped) })}
                  </span>
                )}
                <span className="text-muted-foreground">{tookInline(done.summary.elapsedMs)}</span>
              </span>
              {done.summary.notes.map((n) => (
                <span key={n} className="text-[11.5px] text-muted-foreground">
                  {n}
                </span>
              ))}
            </>
          ) : null}
          {revealPath && (done?.ok || (job.kind === "import" && files.length > 0)) && (
            <div className="mt-0.5 flex flex-wrap gap-1.5">
              {(job.kind === "import" ? files : [revealPath]).slice(0, 1).map((f) => (
                <Button
                  key={f}
                  variant="secondary"
                  size="sm"
                  onClick={() => void transferApi.revealInFinder(f).catch(() => {})}
                  title={f}
                >
                  <FolderSearch />
                  {job.kind === "import" ? tr("transfer.failedRowsShowFinder") : tr("conn.showFinder")}
                </Button>
              ))}
            </div>
          )}
        </div>
      )}
    </div>
  );
}

/** One key per question asked: the next one in the queue (another file's, the window staying
 *  open) gets buttons of its own, so the focus never stays on the one just pressed, which may be
 *  where the new question has its dangerous one. */
const questionKeys = new WeakMap<Question, number>();
let lastQuestionKey = 0;
export function questionKey(q: Question): number {
  let key = questionKeys.get(q);
  if (key === undefined) {
    key = ++lastQuestionKey;
    questionKeys.set(q, key);
  }
  return key;
}

/** A statement of a SQL file failed: skip it, skip every failure, or stop. */
export function SqlErrorQuestion() {
  const questions = useTransfers((s) => s.questions);
  const q: Question | undefined = questions[0];
  const skipRef = useRef<HTMLButtonElement>(null);
  const answer = (d: Decision) => q && useTransfers.getState().answer(q, d);
  // The next question takes the place of the one just answered: a second click meant for that
  // one's button doesn't choose here (going on without a backup, say). 停止 isn't held.
  const hold = useClickHold(q ? questionKey(q) : null, HOLD_DIALOG_MS);
  // Its backup needs a decision: why, as the query tab's confirmation says it.
  const decide = !!q?.withoutBackup && q.error.code === "BACKUP_DECISION";
  const plan = decide && q ? planOf(q.error) : null;
  const why = decide ? decisionText(plan) : null;
  // MariaDB objects no backup holds, lost with the database: running it still backs up the rest.
  const lost = !!why && (plan?.notBackedUp?.length ?? 0) > 0;
  // What would be lost can be named (those objects, another database dropped whole, a history,
  // a sequence, rows the backup can't all read or that it didn't have): Skip is the main button
  // and has the focus, so Return doesn't run it. Only "which tables can't be told" (CALL, DO, a
  // statement it can't read) keeps running it without a backup as the main button.
  const skipMain = lost || (!!why && namesTable(plan?.why ?? null));
  // The main button, which has the focus, also when this question follows another in the window
  // (its buttons are its own, keyed by the question). None: no button has it, Return does nothing.
  const main = q?.alsoBackUp ? "backUpAlso" : q?.withoutBackup && !skipMain ? "noBackup" : "skip";
  // The backup failed, so the statement didn't run: nothing in it failed.
  const backupFailed = q?.error.code === "BACKUP_FAILED";
  return (
    <Dialog open={!!q} onOpenChange={(o) => !o && answer("abort")}>
      {q && (
        // Never taller than the window: the title, the statement and the buttons stay in it, and
        // the explanation above the statement (a long list of what isn't backed up) scrolls.
        <DialogContent className="flex max-h-[calc(100vh-24px)] max-w-[520px] flex-col" hideClose onOpenAutoFocus={(e) => (e.preventDefault(), skipRef.current?.focus())}>
          <DialogHeader className="min-h-0">
            <DialogTitle className="flex shrink-0 items-center gap-2">
              <AlertTriangle className={q.backup || q.alsoBackUp || q.withoutBackup || backupFailed ? "size-4 text-warning" : "size-4 text-destructive"} />
              {q.backup
                ? tr("transfer.backupTooBigTitle", { statement: formatCount(q.statement), line: formatCount(q.line) })
                : tr(q.alsoBackUp || q.withoutBackup || backupFailed ? "transfer.statementNeedsDecisionLine" : "transfer.statementFailedLine", {
                    statement: formatCount(q.statement),
                    line: formatCount(q.line),
                  })}
            </DialogTitle>
            {/* Long names without spaces wrap where they must, instead of running out of the window. */}
            <DialogDescription className="min-h-0 overflow-y-auto text-[12.5px] leading-relaxed text-foreground/80 [overflow-wrap:anywhere]" data-testid="sql-question-text">
              {q.error.message}
              {q.error.hint && <span className="mt-1 block text-muted-foreground">{q.error.hint}</span>}
              {why && <span className="mt-1 block">{why.message}</span>}
              {why?.hint && <span className="mt-1 block whitespace-pre-line text-muted-foreground">{why.hint}</span>}
            </DialogDescription>
          </DialogHeader>
          <pre className="selectable mx-5 mb-4 max-h-40 shrink-0 overflow-auto rounded-md border border-border bg-muted px-2.5 py-2 font-mono text-[11.5px] break-all whitespace-pre-wrap">
            {q.sql}
          </pre>
          {q.backup ? (
            <DialogFooter key={questionKey(q)} className="shrink-0">
              <Button variant="secondary" onClick={() => answer("abort")}>
                {tr("transfer.abort")}</Button>
              <Button variant="secondary" hold={hold} onClick={() => answer("noBackup")} title={tr("transfer.backupNoBackupHint")}>
                {tr("transfer.backupNoBackup")}</Button>
              {q.backup.rowsOk && (
                <Button ref={skipRef} autoFocus hold={hold} onClick={() => answer("rowsOnly")} title={tr("transfer.backupRowsOnlyHint")}>
                  {tr("transfer.backupRowsOnly")}</Button>
              )}
            </DialogFooter>
          ) : (
            // Four buttons don't fit beside the sentence (English least of all): the sentence on a
            // line of its own above them, and the buttons wrap when they don't fit in one row.
            <DialogFooter key={questionKey(q)} className="shrink-0 flex-col items-stretch" data-testid="sql-question-footer">
              <span className="text-[11.5px] text-muted-foreground">{tr("transfer.statementsAlready")}</span>
              <div className="flex min-w-0 flex-wrap items-center justify-end gap-2">
                <Button variant="secondary" onClick={() => answer("abort")}>
                  {tr("transfer.abort")}</Button>
                <Button variant="secondary" hold={hold} onClick={() => answer("skipAll")} title={tr("transfer.skipOneEveryLaterFailure")}>
                  {tr("transfer.skipAll")}</Button>
                <Button ref={main === "skip" ? skipRef : undefined} autoFocus={main === "skip"} variant={main === "skip" ? undefined : "secondary"} hold={hold} onClick={() => answer("skip")}>
                  {tr("tabs.skipContinue")}</Button>
                {q.withoutBackup && (
                  <Button ref={main === "noBackup" ? skipRef : undefined} autoFocus={main === "noBackup"} variant={main === "noBackup" ? undefined : "secondary"} hold={hold} onClick={() => answer("noBackup")} title={tr(lost ? "transfer.runRestBackedUpHint" : "transfer.runWithoutBackupHint")}>
                    {tr(lost ? "transfer.runRestBackedUp" : "transfer.runWithoutBackup")}</Button>
                )}
                {q.alsoBackUp && (
                  // The first few names; every one is in the sentence above.
                  <Button ref={skipRef} autoFocus className="min-w-0 shrink" hold={hold} onClick={() => answer("backUpAlso")} title={tr("transfer.backUpAlsoHint")}>
                    <span className="truncate">{tr("transfer.backUpAlso", { tables: namesText(q.alsoBackUp) })}</span></Button>
                )}
              </div>
            </DialogFooter>
          )}
        </DialogContent>
      )}
    </Dialog>
  );
}
