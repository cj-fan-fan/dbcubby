// The safety net's questions and notices (1.12.0): the decision when a change can't be backed
// up as planned, and the outside changes found on connect. The dialog and the banner
// (components/backup) load the first time they have something to show.
import { create } from "zustand";

import { tr } from "@/i18n";

import type { Decision, DriftReport } from "@/lib/backup";
import type { DbError } from "@/lib/types";

export interface BackupAsk {
  error: DbError;
  resolve: (choice: Decision | null) => void;
}

export const useBackupAsk = create<{ current: BackupAsk | null }>(() => ({ current: null }));

/** Asks how to go on; `null` when cancelled. */
/** The error a cancelled decision leaves: the change was not run. The transaction's state goes
 *  along from `from`; `rollback`: 「回滚」 was chosen, the tab rolls its transaction back. */
export function notRunError(from?: DbError, rollback = false): DbError {
  const tx = from?.data?.tx;
  return {
    kind: "query",
    message: tr(rollback ? "backup.notRunRolledBack" : "backup.notRunCancelled"),
    code: "BACKUP_NOT_RUN",
    ...(tx || rollback ? { data: { ...(tx ? { tx } : {}), ...(rollback ? { rollback: true } : {}) } } : {}),
  };
}

export function askBackupDecision(error: DbError): Promise<Decision | null> {
  return new Promise((resolve) => {
    useBackupAsk.getState().current?.resolve(null);
    useBackupAsk.setState({ current: { error, resolve } });
  });
}

/** Outside changes found on connect, by connection (the banner shows them until dismissed). */
/**
 * `intro`: the connections made before 1.12.0 (snapshots off) for the one-time question;
 * `introDone`: how many got daily snapshots, shown once after "Turn On".
 */
export const useDrift = create<{ reports: Record<string, DriftReport>; intro: string[] | null; introDone: number | null }>(() => ({
  reports: {},
  intro: null,
  introDone: null,
}));

export function showDrift(r: DriftReport) {
  useDrift.setState((s) => ({ reports: { ...s.reports, [r.connId]: r } }));
}

export function dismissDrift(connId: string) {
  useDrift.setState((s) => {
    const next = { ...s.reports };
    delete next[connId];
    return { reports: next };
  });
}
