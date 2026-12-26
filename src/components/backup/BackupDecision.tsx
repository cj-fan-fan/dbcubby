// The question when a change can't be backed up as planned (1.12.0): the tables can't be
// told, the data is over the limit, its size is unknown, or the backup failed. The change has
// not run; the user picks how to go on or cancels. Also: the change was undone because it
// changed tables the backup didn't have; back those up too and run it again, or cancel.
// 2.0.0: a dropped database holds what no backup can hold yet (MariaDB's system-versioned
// tables and sequences): cancel, or run anyway with the rest backed up; what is still to
// decide after that (over the limit) is asked next, on its own.
// Loaded the first time it is needed.
import { AlertTriangle, ShieldAlert } from "lucide-react";
import { useEffect, useId, useRef, useState } from "react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { type ClickHold, HOLD_DIALOG_MS, useClickHold } from "@/hooks/useClickHold";
import { tr } from "@/i18n";
import { type Decision, decisionText, lostLine, namesText, planOf, plansDocs, tableText } from "@/lib/backup";
import { busyCause } from "@/lib/plain/classify";
import { formatBytes } from "@/lib/utils";
import type { DbError } from "@/lib/types";
import { type BackupAsk, useBackupAsk } from "@/stores/backupAsk";

const OWN_CHECKS = ["BACKUP_FEWER_ROWS", "BACKUP_FOLLOW", "BACKUP_OTHER_DATABASE"];

export default function BackupDecision() {
  const current = useBackupAsk((s) => s.current);
  if (!current) return null;
  return <Ask key={current.error.message} ask={current} />;
}

function Ask({ ask }: { ask: BackupAsk }) {
  const cancelRef = useRef<HTMLButtonElement>(null);
  const finish = (choice: Decision | null) => {
    useBackupAsk.setState({ current: null });
    ask.resolve(choice);
  };
  useEffect(() => {
    requestAnimationFrame(() => cancelRef.current?.focus());
  }, []);
  // It appears right after a click elsewhere (a confirmation's 执行) and can follow another
  // decision at once: a second click meant for that doesn't go on without a backup.
  const hold = useClickHold(ask, HOLD_DIALOG_MS);

  const err = ask.error;
  if (err.code === "BACKUP_NOT_COVERED") return <NotCovered error={err} finish={finish} cancelRef={cancelRef} hold={hold} />;
  const plan = planOf(err);
  const failed = err.code === "BACKUP_FAILED";
  const cause = typeof err.data?.cause === "string" ? err.data.cause : err.message;
  const causeCode = typeof err.data?.causeCode === "string" ? err.data.causeCode : null;
  // 1.15.0: a lock or a timeout (the backup reads the rows FOR UPDATE; PostgreSQL's statistics
  // wait on ACCESS EXCLUSIVE) is "the table is busy": wait and try again, and 「不备份，继续」
  // is still there but not the main way out. The server's own words go under 详细信息.
  // PostgreSQL: the transaction failed on the way, so neither trying again nor going on without a
  // backup can work; it is rolled back first.
  const aborted = err.data?.txAborted === true;
  // Asked first, before the size or anything else: no "run without a backup" at this step.
  const lost = !failed && !aborted && !!lostLine(plan);
  const busy = aborted || lost ? false : failed ? busyCause(causeCode) : !!plan?.sizeUnknown && busyCause(plan.sizeCause);
  const docs = plansDocs(plan);
  let message: string;
  let hint: string | null = null;
  if (aborted) {
    message = tr("backup.txAbortedMessage");
    hint = tr("backup.txAbortedHint");
  } else if (busy) {
    message = failed ? tr("backup.busyFailedMessage") : tr("backup.busySizeMessage");
    hint = tr("backup.busyHint");
  } else if (failed) {
    message = tr("backup.failedMessagePlain");
    // Our own check on the backup (rows missing, another database): that sentence, not disk space.
    hint = causeCode && OWN_CHECKS.includes(causeCode) ? cause : tr("backup.failedHint");
  } else {
    ({ message, hint } = decisionText(plan));
  }
  const tables = lost ? [] : (plan?.tables ?? []);
  // Waiting for someone, or rows that turned up in between: the same again may well work.
  const again = busy || (!aborted && plan?.why?.why === "moreRows");
  const rowsOffered = !failed && !aborted && !lost && !!plan?.rowsAvailable;
  // Our own time limit on the statistics: nothing came back from the server to quote.
  const sizeCause = plan?.sizeCause === "TIMEOUT" ? tr("backup.sizeTimeoutRaw") : (plan?.sizeCause ?? null);
  const raw = failed ? [causeCode ? `[${causeCode}]` : "", cause].filter(Boolean).join(" ") : busy || aborted ? sizeCause : null;

  return (
    <Dialog open onOpenChange={(o) => !o && finish(null)}>
      <DialogContent className="max-w-[480px]" hideClose onOpenAutoFocus={(e) => e.preventDefault()}>
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <ShieldAlert className="size-4 text-warning" />
            {failed ? tr("backup.failedTitle") : tr("backup.decisionTitle")}
          </DialogTitle>
          {/* Long names without spaces wrap where they must, instead of running out of the window. */}
          <DialogDescription className="text-[12.5px] leading-relaxed whitespace-pre-line text-foreground/80 [overflow-wrap:anywhere]">{message}</DialogDescription>
        </DialogHeader>
        <div className="mx-5 mb-4 flex min-w-0 flex-col gap-2 text-[12px]">
          {hint && <div className="whitespace-pre-line text-muted-foreground [overflow-wrap:anywhere]">{hint}</div>}
          {tables.length > 0 && (
            <ul className="selectable flex max-h-32 flex-col gap-0.5 overflow-auto rounded-md border border-border bg-muted px-2.5 py-1.5 font-mono text-[11.5px]">
              {tables.map((t) => (
                <li key={`${t.schema}.${t.name}`} className="flex justify-between gap-3">
                  <span className="min-w-0 truncate" title={tableText(t)}>{tableText(t)}</span>
                  <span className="shrink-0 text-muted-foreground">{t.bytes != null ? formatBytes(t.bytes) : "?"}</span>
                </li>
              ))}
            </ul>
          )}
          {raw && <RawCause text={raw} />}
          {rowsOffered && <div className="text-muted-foreground">{docs ? tr("backup.docsNoLimitHint") : plan?.mode === "rows" ? tr("backup.rowsNoLimitHint") : tr("backup.rowsOnlyHint")}</div>}
          {!aborted && !lost && (
            <div className="flex items-start gap-1 text-destructive">
              <AlertTriangle className="mt-0.5 size-3 shrink-0" />
              <span>{tr("backup.skipWarning")}</span>
            </div>
          )}
        </div>
        <DialogFooter>
          {again && (
            <Button variant="ghost" size="sm" className="mr-auto text-muted-foreground" data-testid="backup-skip" hold={hold} onClick={() => finish("skip")}>
              {tr("backup.skipAndRun")}
            </Button>
          )}
          <Button ref={cancelRef} variant="secondary" onClick={() => finish(null)}>
            {tr("tabs.cancel")}
          </Button>
          {again && (
            <Button variant="default" data-testid="backup-retry" hold={hold} onClick={() => finish("retry")}>
              {tr("backup.retry")}
            </Button>
          )}
          {rowsOffered && !again && (
            <Button variant="default" hold={hold} onClick={() => finish("rowsOnly")}>
              {docs ? tr("backup.docsNoLimit") : plan?.mode === "rows" ? tr("backup.rowsNoLimit") : tr("backup.rowsOnly")}
            </Button>
          )}
          {aborted && (
            <Button variant="default" data-testid="backup-rollback" hold={hold} onClick={() => finish("rollback")}>
              {tr("backup.txRollback")}
            </Button>
          )}
          {lost && (
            <Button variant="destructive" data-testid="backup-accept-lost" hold={hold} onClick={() => finish("acceptLost")}>
              {tr("backup.runAnywayLost")}
            </Button>
          )}
          {!again && !aborted && !lost && (
            <Button variant="destructive" data-testid="backup-skip" hold={hold} onClick={() => finish("skip")}>
              {tr("backup.skipAndRun")}
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

/** The server's own words, collapsed under 详细信息 (still read by screen readers). */
function RawCause({ text }: { text: string }) {
  const [open, setOpen] = useState(false);
  const id = useId();
  return (
    <div>
      <button type="button" className="text-primary hover:underline" aria-expanded={open} aria-controls={id} onClick={() => setOpen(!open)}>
        {open ? tr("plain.hideDetails") : tr("plain.details")}
      </button>
      <div id={id} data-testid="backup-raw" className={open ? "selectable mt-1 rounded-md border border-border bg-muted px-2.5 py-1.5 font-mono text-[11.5px] break-words" : "sr-only"}>
        {text}
      </div>
    </div>
  );
}

function NotCovered({ error, finish, cancelRef, hold }: { error: DbError; finish: (c: Decision | null) => void; cancelRef: React.RefObject<HTMLButtonElement>; hold: ClickHold }) {
  const tables = Array.isArray(error.data?.tables) ? (error.data.tables as unknown[]).filter((t): t is string => typeof t === "string") : [];
  const list = tables.join(tr("common.listSep"));
  return (
    <Dialog open onOpenChange={(o) => !o && finish(null)}>
      <DialogContent className="max-w-[480px]" hideClose onOpenAutoFocus={(e) => e.preventDefault()}>
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <ShieldAlert className="size-4 text-warning" />
            {tr("backup.decisionTitle")}
          </DialogTitle>
          {/* Every table named here; the button names the first few. */}
          <DialogDescription className="text-[12.5px] leading-relaxed whitespace-pre-line text-foreground/80 [overflow-wrap:anywhere]">
            {tr("backup.notCoveredMessage", { tables: list })}
          </DialogDescription>
        </DialogHeader>
        <div className="mx-5 mb-4 text-[12px] text-muted-foreground">{tr("backup.notCoveredHint")}</div>
        <DialogFooter>
          <Button ref={cancelRef} variant="secondary" onClick={() => finish(null)}>
            {tr("tabs.cancel")}
          </Button>
          <Button variant="default" className="min-w-0 shrink" data-testid="backup-cover" hold={hold} onClick={() => finish("auto")}>
            <span className="truncate">{tr("backup.coverAndRetry", { tables: namesText(tables) })}</span>
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
