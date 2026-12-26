import { GitCommitHorizontal } from "lucide-react";
import { useEffect } from "react";
import { create } from "zustand";

import { Button } from "@/components/ui/button";
import { focusSafeChoice, SAFE_CHOICE } from "@/components/ui/safeChoice";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { ProdBadge } from "@/components/ui/toolbar";
import { HOLD_DIALOG_MS, useClickHold } from "@/hooks/useClickHold";
import { formatDuration } from "@/lib/utils";
import { tr } from "@/i18n";

export type TxChoice = "commit" | "rollback" | "cancel";

export interface TxChoiceTab {
  title: string;
  connName: string;
  database: string | null;
  statements: number;
  startedAt: number | null;
  failed: boolean;
  prod: boolean;
}

interface Request {
  /** What the user is doing: "关闭标签页", "断开连接", "退出"… */
  action: string;
  tabs: TxChoiceTab[];
  resolve: (choice: TxChoice) => void;
}

const useTxChoice = create<{ current: Request | null }>(() => ({ current: null }));

/** Asks whether to commit or roll back open transactions before `action`. */
export function chooseTxEnd(action: string, tabs: TxChoiceTab[]): Promise<TxChoice> {
  return new Promise((resolve) => {
    useTxChoice.getState().current?.resolve("cancel");
    useTxChoice.setState({ current: { action, tabs, resolve } });
  });
}

export function TxChoiceHost() {
  const current = useTxChoice((s) => s.current);
  const finish = (choice: TxChoice) => {
    current?.resolve(choice);
    useTxChoice.setState({ current: null });
  };
  // It can follow another question at once (unsaved changes, before closing): a second click
  // meant for that one's button doesn't commit or roll back.
  const endHold = useClickHold(current, HOLD_DIALOG_MS);

  useEffect(() => {
    if (current) requestAnimationFrame(focusSafeChoice);
  }, [current]);

  const tabs = current?.tabs ?? [];
  const allFailed = tabs.length > 0 && tabs.every((t) => t.failed);
  const someFailed = tabs.some((t) => t.failed);
  const prod = tabs.some((t) => t.prod);
  const one = tabs.length === 1;

  return (
    <Dialog open={!!current} onOpenChange={(o) => !o && finish("cancel")}>
      {current && (
        <DialogContent
          className="max-w-[460px]"
          hideClose
          onOpenAutoFocus={(e) => e.preventDefault()}
          onInteractOutside={(e) => e.preventDefault()}
        >
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2">
              <GitCommitHorizontal className="size-4 text-warning" />
              {one ? tr("tabs.transactionIsntCommitted") : tr("tabs.transactionsTabsArentCommitted", { tabsCount: tabs.length })}
              {prod && (
                <ProdBadge />
              )}
            </DialogTitle>
            <DialogDescription className="text-[12.5px] leading-relaxed text-foreground/80">
              {tr("tabs.commitRollBackBefore", { action: current.action, failedNote: allFailed
                ? tr("tabs.transactionFailedWasAbortedOnly")
                : someFailed
                  ? tr("tabs.abortedTransactionsOnlyRolledBack")
                  : tr("tabs.rollingBackUndoesEveryChange") })}
            </DialogDescription>
          </DialogHeader>
          <div className="mx-5 mb-4 flex max-h-52 flex-col divide-y divide-border overflow-auto rounded-md border border-border text-xs">
            {tabs.map((t, i) => (
              <div key={i} className="flex items-center gap-2 px-2.5 py-1.5">
                <span
                  className={t.failed ? "size-1.5 shrink-0 rounded-full bg-destructive" : "size-1.5 shrink-0 rounded-full bg-warning"}
                />
                <span className="font-medium">{t.title}</span>
                <span className="min-w-0 truncate text-muted-foreground">
                  {t.connName}
                  {t.database ? ` · ${t.database}` : ""}
                </span>
                <span className="ml-auto shrink-0 text-muted-foreground tabular-nums">
                  {t.failed ? (
                    <span className="text-destructive">{tr("tabs.aborted")}</span>
                  ) : (
                    tr("tabs.statementsNow", { statements: t.statements, elapsed: t.startedAt ? ` · ${formatDuration(Date.now() - t.startedAt)}` : "" })
                  )}
                </span>
              </div>
            ))}
          </div>
          <DialogFooter>
            <Button {...SAFE_CHOICE} variant="ghost" onClick={() => finish("cancel")}>
              {tr("tabs.cancel")}</Button>
            <Button variant="secondary" hold={endHold} onClick={() => finish("rollback")}>
              {tr("tabs.rollBack")}</Button>
            <Button onClick={() => finish("commit")} hold={endHold} disabled={allFailed} title={allFailed ? tr("tabs.transactionWasAbortedOnlyRolled") : undefined}>
              {tr("tabs.commit")}</Button>
          </DialogFooter>
        </DialogContent>
      )}
    </Dialog>
  );
}
