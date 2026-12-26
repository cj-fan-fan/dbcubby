// Transaction controls shared by query and table tabs: commit mode, 提交 / 回滚, banners.
import { AlertTriangle, Check, Loader2, Undo2, Unplug, X } from "lucide-react";

import { Button } from "@/components/ui/button";
import { TbHide, TbText } from "@/components/ui/toolbar";
import { SHORTCUT_LABELS } from "@/lib/commands";
import { cn } from "@/lib/utils";
import { type CommitMode, txOpen, type TxTab, useTabs } from "@/stores/tabs";
import { tr, trx } from "@/i18n";

/** 自动提交 | 手动提交 */
export function CommitModeSwitch({
  mode,
  disabled,
  onChange,
  table = false,
}: {
  mode: CommitMode;
  disabled: boolean;
  onChange: (m: CommitMode) => void;
  /** Table tabs: the titles talk about saving. */
  table?: boolean;
}) {
  const item = (m: CommitMode, label: string, suffix: string, title: string) => (
    <button
      role="radio"
      aria-checked={mode === m}
      disabled={disabled}
      title={title}
      onClick={() => onChange(m)}
      className={cn(
        "h-[20px] rounded-[4px] px-2 text-xs whitespace-nowrap text-muted-foreground disabled:opacity-50",
        mode === m ? "bg-background text-foreground shadow-[0_0.5px_2px_rgba(0,0,0,0.15)]" : "hover:text-foreground",
      )}
    >
      {label}
      <TbHide step={3}>{suffix}</TbHide>
    </button>
  );
  return (
    <div role="radiogroup" aria-label={tr("tabs.commitMode")} className="flex h-6 items-center gap-px rounded-md bg-muted p-[2px]">
      {item("auto", tr("tabs.auto"), tr("tabs.autoCommitSuffix"), table ? tr("tabs.savingRunsOneTransactionCommits") : tr("tabs.everyStatementTakesEffectSoon"))}
      {item(
        "manual",
        tr("tabs.manual"),
        tr("tabs.manualCommitSuffix"),
        table ? tr("tabs.savingRunsWithoutCommittingTransacti") : tr("tabs.transactionStartsBeforeFirstStatemen"),
      )}
    </div>
  );
}

/** 提交 / 回滚, shown in manual mode or while a transaction is open. `keep`: they keep their text
 *  however narrow the row (simple mode). */
export function TxButtons({ tab, busy, keep }: { tab: TxTab; busy: boolean; keep?: boolean }) {
  const { endTx } = useTabs.getState();
  const open = txOpen(tab);
  const failed = tab.tx?.status === "failed";
  if (tab.commitMode !== "manual" && !open) return null;
  return (
    <>
      <Button
        size="sm"
        variant="secondary"
        disabled={!open || failed || busy}
        onClick={() => void endTx(tab.id, true)}
        title={failed ? tr("tabs.transactionWasAbortedOnlyRolled") : tr("tabs.commitTransactionTx", { tx_commit: SHORTCUT_LABELS.tx_commit })}
      >
        {tab.txBusy ? <Loader2 className="animate-spin" /> : <Check />}
        <TbText step={3} keep={keep}>{tr("tabs.commit")}</TbText>
        {open && !failed && tab.tx!.statements > 0 && (
          <span className="rounded-full bg-warning/15 px-1.5 text-[10.5px] text-warning tabular-nums">
            {tab.tx!.statements}
          </span>
        )}
      </Button>
      <Button
        size="sm"
        variant="secondary"
        disabled={!open || busy}
        onClick={() => void endTx(tab.id, false)}
        title={tr("tabs.rollBackTransactionTx", { tx_rollback: SHORTCUT_LABELS.tx_rollback })}
      >
        <Undo2 />
        <TbText step={3} keep={keep}>{tr("tabs.rollBack")}</TbText>
      </Button>
    </>
  );
}

/** Aborted (PostgreSQL), lost or rolled-back-instead-of-committed transactions. */
export function TxBanner({ tab, busy }: { tab: TxTab; busy: boolean }) {
  const { endTx, dismissTxNotice } = useTabs.getState();
  const notice = tab.txNotice;
  const table = tab.kind === "table";
  if (tab.tx?.status === "failed") {
    return (
      <Banner tone="error" icon={<AlertTriangle />}>
        <span>
          <b className="font-semibold">{tr("layout.transactionAborted")}</b>
          {tr("tabs.statementTransactionFailedServerReje")}<b className="font-semibold">{tr("tabs.rollBackContinue")}</b>{tr("tabs.fullStop")}</span>
        <Button size="sm" variant="destructive" className="ml-auto shrink-0" disabled={busy} onClick={() => void endTx(tab.id, false)}>
          {tab.txBusy ? <Loader2 className="animate-spin" /> : <Undo2 />}
          {trx("tabs.rollBackTxrollback", { txRollback: <span className="opacity-70">{SHORTCUT_LABELS.tx_rollback}</span> })}
        </Button>
      </Banner>
    );
  }
  if (notice?.kind === "lost") {
    return (
      <Banner tone="error" icon={<Unplug />}>
        <span>
          <b className="font-semibold">{tr("tabs.connectionWasLostTransaction")}</b>
          {tr("tabs.serverRollsBackAutomatically", { statementsNote: notice.statements > 0 ? tr("tabs.statementsRunTransactionWerentCommit", { statements: notice.statements }) : tr("tabs.colon"), gridNote: table
            ? tr("tabs.gridMayShowDataNever")
            : tr("tabs.runningStatementOpensNewConnection", { txNote: tab.commitMode === "manual" ? tr("tabs.newTransaction") : "" }) })}
        </span>
        <DismissButton onClick={() => dismissTxNotice(tab.id)} />
      </Banner>
    );
  }
  if (notice?.kind === "abortedCommit") {
    return (
      <Banner tone="warning" icon={<AlertTriangle />}>
        <span>
          {tr("tabs.transactionHadAlreadyFailedBeen")}<b className="font-semibold">{tr("tabs.commitBecameRollback")}</b>{tr("tabs.noneChangesWereSaved")}</span>
        <DismissButton onClick={() => dismissTxNotice(tab.id)} />
      </Banner>
    );
  }
  return null;
}

export function Banner({
  tone,
  icon,
  children,
}: {
  tone: "error" | "warning" | "info";
  icon: React.ReactNode;
  children: React.ReactNode;
}) {
  return (
    <div
      role={tone === "info" ? "status" : "alert"}
      className={cn(
        "flex min-h-9 shrink-0 items-center gap-2 border-b px-3 py-1 text-[12.5px] [&>svg]:size-4 [&>svg]:shrink-0",
        tone === "error"
          ? "border-destructive/25 bg-destructive/[0.07] [&>svg]:text-destructive"
          : tone === "warning"
            ? "border-warning/25 bg-warning/[0.08] [&>svg]:text-warning"
            : "border-border bg-muted/60 [&>svg]:text-muted-foreground",
      )}
    >
      {icon}
      {children}
    </div>
  );
}

export function DismissButton({ onClick }: { onClick: () => void }) {
  return (
    <button
      onClick={onClick}
      title={tr("tabs.got")}
      className="ml-auto flex size-6 shrink-0 items-center justify-center rounded text-muted-foreground hover:bg-hover hover:text-foreground"
    >
      <X className="size-3.5" />
    </button>
  );
}
