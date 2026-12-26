import { AlertCircle, CheckCircle2, Inbox, Loader2, Undo2, Waypoints } from "lucide-react";
import { useEffect, useState } from "react";

import { AgentChip } from "@/components/agent/AgentChip";
import { plainWhat, usePlain, usePlainMode } from "@/components/novice/PlainError";
import { ScheduleChip } from "@/components/schedule/ScheduleChip";
import { ENVIRONMENTS } from "@/lib/colors";
import { notStopped } from "@/lib/plain/classify";
import type { DbError, TunnelEvent } from "@/lib/types";
import { cn, formatCount, formatDuration, formatMs } from "@/lib/utils";
import { sshChainText, useConnections } from "@/stores/connections";
import { tabDatabase, txOpen, type TxTab, unsavedCount, useTabs } from "@/stores/tabs";
import { notesApi } from "@/lib/notes";
import { useNotes } from "@/stores/notes";
import { tr } from "@/i18n";

/** Proposals from AI agents waiting in 库的说明 (1.8.0): a click opens the first one's database. */
function NotesChip() {
  const n = useNotes((s) => s.proposals);
  if (!n) return null;
  return (
    <button
      type="button"
      title={tr("layout.notesSuggestedAIAgentsThey")}
      className="flex items-center gap-1 rounded px-1.5 text-primary hover:bg-hover"
      onClick={() =>
        void notesApi.proposals().then((list) => {
          const p = list[0];
          if (p) useTabs.getState().openNotes(p.connId, p.database, "proposals");
        }, () => {})
      }
    >
      <Inbox className="size-3" />
      {tr("layout.noteSuggestions", { n })}</button>
  );
}

/**
 * An error in the status bar. Simple mode says it plainly when it can (the database's own words
 * stay in the tooltip and the error panel): a long English message would otherwise push the
 * connection name out.
 */
export function StatusErrorText({ error, code }: { error: DbError & { cancelled?: boolean; saysStopped?: boolean }; code: boolean }) {
  const plain = usePlain(error);
  const lead = usePlainMode() === "lead";
  if (lead && plain) {
    return (
      <span className="truncate" data-testid="status-plain">
        {plainWhat(plain.id)}
      </span>
    );
  }
  return (
    <span className="truncate">
      {error.cancelled && !error.saysStopped ? tr("layout.stoppedPrefix") : ""}
      {code && error.code && error.code !== "CANCELLED" && error.code !== "BACKUP_NOT_RUN" && !notStopped(error.code) ? `[${error.code}] ` : ""}
      {error.message}
    </span>
  );
}

export function StatusBar() {
  const tab = useTabs((s) => s.tabs.find((t) => t.id === s.activeId));
  const cfg = useConnections((s) => (tab ? s.configs.find((c) => c.id === tab.connId) : undefined));
  const conn = useConnections((s) => (tab ? s.status[tab.connId] : undefined));
  const tunnel = useConnections((s) => (tab ? s.tunnels[tab.connId] : undefined));

  let left: React.ReactNode = null;
  if (tab && cfg) {
    const env = ENVIRONMENTS.find((e) => e.key === cfg.environment);
    const db = tabDatabase(tab);
    left = (
      <span className="flex min-w-0 items-center gap-1.5">
        {cfg.environment === "prod" && (
          <span className="rounded-[3px] bg-prod px-1 text-[10px] leading-[14px] font-semibold text-white">
            {env?.name}
          </span>
        )}
        <span className="truncate">
          {cfg.name}
          {db ? ` · ${db}` : ""}
        </span>
        {conn?.serverVersion && <span className="truncate text-faint-foreground">{conn.serverVersion}</span>}
        {sshChainText(cfg) && <SshChip chain={sshChainText(cfg)!} tunnel={tunnel} />}
      </span>
    );
  }

  let right: React.ReactNode = null;
  if (tab?.kind === "query") {
    if (tab.txBusy) {
      right = (
        <span className="flex items-center gap-1">
          <Loader2 className="size-3 animate-spin" /> {tr("layout.endingTransaction")}</span>
      );
    } else if (tab.running || tab.saving) {
      right = (
        <span className="flex items-center gap-1">
          <Loader2 className="size-3 animate-spin" /> {tab.saving ? tr("layout.saving") : tr("layout.running")}
        </span>
      );
    } else if (tab.saveError) {
      right = (
        <span className="flex min-w-0 items-center gap-1 text-destructive" title={tab.saveError.message}>
          <AlertCircle className="size-3 shrink-0" />
          <span className="truncate">
            {tab.saveError.inTx ? tr("layout.couldntSaveStatementWasUndone") : tr("layout.couldntSaveEverythingWasRolled")}
            {tab.saveError.row ? ` · ${tab.saveError.row}` : ""} · {tab.saveError.message}
          </span>
        </span>
      );
    } else if (unsavedCount(tab) > 0) {
      right = <span className="text-warning">{tr("layout.unsavedChangesSSave", { tab: unsavedCount(tab) })}</span>;
    } else if (tab.txNotice && tab.txNotice.kind !== "lost") {
      const n = tab.txNotice;
      right = (
        <span className={cn("flex items-center gap-1", n.kind === "abortedCommit" && "text-warning")}>
          {n.kind === "committed" ? <CheckCircle2 className="size-3 text-success" /> : <Undo2 className="size-3" />}
          {n.kind === "committed" ? tr("layout.committed") : n.kind === "rolledBack" ? tr("layout.rolledBack") : tr("layout.transactionAbortedRolledBack")}
          {n.statements > 0 ? tr("layout.statements", { statements: n.statements }) : ""}
          {tab.saved?.rolledBack ? tr("layout.valuesSavedGridWereUndone") : ""}
        </span>
      );
    } else if (tab.saved) {
      const s = tab.saved;
      right = (
        <span className="flex min-w-0 items-center gap-1" title={tr("layout.onlyColumnsEditedRowsTables")}>
          <CheckCircle2 className="size-3 shrink-0 text-success" />
          <span className="truncate">
            {tr("layout.otherColumnsMayOutDate", { txState: s.committed ? tr("layout.savedStatements", { statements: s.statements }) : tr("layout.statementsRunNotCommitted", { statements: s.statements }), elapsedMs: formatMs(s.elapsedMs) })}</span>
        </span>
      );
    } else if (tab.error) {
      right = (
        <span
          className={cn(
            "flex min-w-0 items-center gap-1",
            tab.error.cancelled ? "text-muted-foreground" : "text-destructive",
          )}
          title={tab.error.message}
        >
          <AlertCircle className="size-3 shrink-0" />
          <StatusErrorText error={tab.error} code />
        </span>
      );
    } else if (tab.results.length > 0 && tab.lastRun) {
      const r = tab.results[Math.min(tab.activeResult, tab.results.length - 1)];
      const parts: string[] = [];
      if (tab.lastRun.statements > 1) parts.push(tr("layout.statementCount", { statements: tab.lastRun.statements }));
      if (tab.results.length > 1) parts.push(tr("layout.results", { resultsCount: tab.results.length }));
      if (r.isQuery) parts.push(tr("layout.rows", { rowsCount: formatCount(r.rows.length), moreAvailable: r.hasMore ? tr("layout.moreAvailable") : "" }));
      if (r.rowsAffected !== null) parts.push(tr("layout.rowsAffected", { rowsAffected: formatCount(r.rowsAffected) }));
      if (!r.isQuery && r.rowsAffected === null) parts.push(tr("layout.succeeded"));
      parts.push(formatMs(tab.lastRun.elapsedMs));
      right = (
        <span className="flex items-center gap-1">
          <CheckCircle2 className="size-3 text-success" />
          {parts.join(" · ")}
        </span>
      );
    }
  } else if (tab?.kind === "mongo") {
    if (tab.running) {
      right = (
        <span className="flex items-center gap-1">
          <Loader2 className="size-3 animate-spin" /> {tr("layout.runningMenu")}</span>
      );
    } else if (tab.error) {
      right = (
        <span
          className={cn("flex min-w-0 items-center gap-1", tab.error.cancelled ? "text-muted-foreground" : "text-destructive")}
          title={tab.error.message}
        >
          <AlertCircle className="size-3 shrink-0" />
          <StatusErrorText error={tab.error} code />
        </span>
      );
    } else if (tab.results.length > 0 && tab.lastRun) {
      const r = tab.results[Math.min(tab.activeResult, tab.results.length - 1)].result;
      const parts: string[] = [];
      if (tab.lastRun.statements > 1) parts.push(tr("layout.statementCount", { statements: tab.lastRun.statements }));
      if (r.kind === "documents") parts.push(tr("layout.documents", { docsCount: formatCount(r.docs.length), moreAvailable: r.hasMore ? tr("layout.moreAvailable") : "" }));
      else if (r.message) parts.push(r.message);
      else parts.push(tr("layout.succeeded"));
      parts.push(formatMs(tab.lastRun.elapsedMs));
      right = (
        <span className="flex items-center gap-1">
          <CheckCircle2 className="size-3 text-success" />
          {parts.join(" · ")}
        </span>
      );
    }
  } else if (tab && (tab.kind === "collection" || tab.kind === "redisKey" || tab.kind === "redisConsole" || tab.kind === "er" || tab.kind === "schemaDiff" || tab.kind === "dataDiff" || tab.kind === "snapshots" || tab.kind === "schedules" || tab.kind === "agentActivity" || tab.kind === "status" || tab.kind === "users" || tab.kind === "notes" || tab.kind === "backup" || tab.kind === "health" || tab.kind === "qa")) {
    if (tab.busy) {
      right = (
        <span className="flex items-center gap-1">
          <Loader2 className="size-3 animate-spin" /> {tab.status?.text ?? tr("layout.loading")}
        </span>
      );
    } else if (tab.status) {
      right = (
        <span
          className={cn(
            "flex min-w-0 items-center gap-1",
            tab.status.tone === "error" && "text-destructive",
          )}
          title={tab.status.text}
        >
          {tab.status.tone === "error" && <AlertCircle className="size-3 shrink-0" />}
          <span className="truncate">{tab.status.text}</span>
        </span>
      );
    }
  } else if (tab?.kind === "table") {
    const unsaved = unsavedCount(tab);
    if (tab.saving || tab.txBusy || tab.loading) {
      right = (
        <span className="flex items-center gap-1">
          <Loader2 className="size-3 animate-spin" /> {tab.saving ? tr("layout.saving") : tab.txBusy ? tr("layout.endingTransactionMenu") : tr("layout.loading")}
        </span>
      );
    } else if (tab.saveError) {
      right = (
        <span className="flex min-w-0 items-center gap-1 text-destructive" title={tab.saveError.message}>
          <AlertCircle className="size-3 shrink-0" />
          <span className="truncate">
            {tab.saveError.inTx ? tr("layout.couldntSaveStatementWasUndone") : tr("layout.couldntSaveEverythingWasRolled")}
            {tab.saveError.row ? ` · ${tab.saveError.row}` : ""} · {tab.saveError.message}
          </span>
        </span>
      );
    } else if (unsaved > 0) {
      right = <span className="text-warning">{tr("layout.unsavedSave", { unsaved })}</span>;
    } else if (tab.txNotice && tab.txNotice.kind !== "lost") {
      const n = tab.txNotice;
      right = (
        <span className={cn("flex items-center gap-1", n.kind === "abortedCommit" && "text-warning")}>
          {n.kind === "committed" ? <CheckCircle2 className="size-3 text-success" /> : <Undo2 className="size-3" />}
          {n.kind === "committed" ? tr("layout.committed") : n.kind === "rolledBack" ? tr("layout.rolledBackGridWasRestored") : tr("layout.transactionAbortedRolledBack")}
          {n.statements > 0 ? tr("layout.statements", { statements: n.statements }) : ""}
        </span>
      );
    } else if (tab.saved) {
      const s = tab.saved;
      right = (
        <span className="flex items-center gap-1">
          <CheckCircle2 className="size-3 text-success" />
          {s.committed ? tr("layout.savedStatements", { statements: s.statements }) : tr("layout.statementsRunNotCommitted", { statements: s.statements })} · {formatMs(s.elapsedMs)}
        </span>
      );
    } else if (tab.error) {
      right = (
        <span className="flex min-w-0 items-center gap-1 text-destructive">
          <AlertCircle className="size-3 shrink-0" />
          <StatusErrorText error={tab.error} code={false} />
        </span>
      );
    } else if (tab.result) {
      const from = tab.page * tab.pageSize;
      const parts = [
        tab.result.rows.length
          ? tr("layout.rowRange", { from: formatCount(from + 1), to: formatCount(from + tab.result.rows.length) })
          : tr("layout.noData"),
      ];
      if (tab.totalRows !== null) parts.push(tr("layout.rowsTotal", { totalRows: formatCount(tab.totalRows) }));
      parts.push(formatMs(tab.result.elapsedMs));
      right = <span>{parts.join(" · ")}</span>;
    }
  }

  return (
    <div
      className={cn(
        "flex h-6 shrink-0 items-center justify-between gap-4 border-t border-border bg-sidebar px-3 text-[11.5px] text-muted-foreground",
        cfg?.environment === "prod" && "border-t-prod/60",
      )}
    >
      {/* The connection keeps its name (up to half the bar); a long message on the right is cut instead. */}
      <div className="flex max-w-[50%] min-w-0 shrink-0 items-center" data-testid="status-left">{left}</div>
      <div className="flex min-w-0 flex-1 items-center justify-end gap-3">
        {txOpen(tab) && <TxChip tab={tab} />}
        {right}
        <ScheduleChip />
        <NotesChip />
        <AgentChip />
      </div>
    </div>
  );
}

/** "事务中 · 已执行 3 条 · 1 分 05 秒" while a transaction is open. */
function TxChip({ tab }: { tab: TxTab }) {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const t = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(t);
  }, []);
  const tx = tab.tx!;
  const failed = tx.status === "failed";
  const parts = [failed ? tr("layout.transactionAbortedRollBackContinue") : tr("layout.transaction"), tr("layout.statementsRun", { statements: tx.statements })];
  if (tx.startedAt) parts.push(tr("layout.for", { duration: formatDuration(now - tx.startedAt) }));
  return (
    <span
      className={cn(
        "flex shrink-0 items-center gap-1.5 rounded-[3px] px-1.5 leading-[16px] font-medium",
        failed ? "bg-destructive/12 text-destructive" : "bg-warning/12 text-warning",
      )}
      title={failed ? tr("layout.statementTransactionFailedRollBack") : tr("layout.uncommittedChangesCommitCRoll")}
    >
      <span className={cn("size-1.5 rounded-full", failed ? "bg-destructive" : "animate-pulse bg-warning")} />
      {parts.join(" · ")}
    </span>
  );
}

/** "SSH" in the status bar; red with the reason when the tunnel is down. */
function SshChip({ chain, tunnel }: { chain: string; tunnel?: TunnelEvent }) {
  const state = tunnel?.state;
  const title = tr("layout.mac", { chain, localPort: tunnel ? tr("layout.localPort", { localPort: tunnel.localPort }) : "" });
  if (state === "down") {
    return (
      <span className="flex min-w-0 items-center gap-1 text-destructive" title={title}>
        <AlertCircle className="size-3 shrink-0" />
        <span className="truncate">{tr("layout.sshTunnelDownReconnectingFailed", { message: tunnel?.message })}</span>
      </span>
    );
  }
  return (
    <span
      className={cn(
        "flex shrink-0 items-center gap-1 rounded-[3px] border px-1 text-[10.5px] leading-[14px]",
        state === "reconnecting" ? "border-warning/60 text-warning" : "border-border-strong text-muted-foreground",
      )}
      title={title}
    >
      {state === "reconnecting" ? <Loader2 className="size-2.5 animate-spin" /> : <Waypoints className="size-2.5" />}
      {state === "reconnecting" ? tr("layout.reconnectingSSH") : "SSH"}
    </span>
  );
}
