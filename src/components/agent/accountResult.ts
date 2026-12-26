// What the AI agent tab shows about an agent account's statements (made or synced): the lines
// of the preview, then a line in the tab when everything went through, else the statements with
// what each did.
import type { AccountApplied, AccountPlan } from "@/lib/agent";
import type { StepResult } from "@/lib/users";
import { tr } from "@/i18n";

export type AccountResult =
  | { flash: string }
  /** `partial`: the tab offers to sync again (true), stops offering it (false), or stays as it is (null). */
  | { title: string; message: string; ok: boolean; steps: StepResult[]; partial: boolean | null };

/** `done`: the line for a plan that went through; `mysql`: the statements ran one by one. */
export function accountResult(out: AccountApplied, mysql: boolean, done: string, failTitle: string): AccountResult {
  // MySQL runs the statements one by one: some may have run (revokes come first, so what is
  // left reads less, never more) — the owner should sync again.
  const someRan = out.steps.some((st) => st.status === "done");
  if (!out.ok && someRan && mysql) {
    return { title: tr("agent.onlyPartlyRan", { failTitle }), message: tr("agent.earlierStatementsTookEffectRevokes"), ok: false, steps: out.steps, partial: true };
  }
  if (!out.ok) return { title: failTitle, message: tr("agent.notAllStatementsBelowSucceeded"), ok: false, steps: out.steps, partial: null };
  // MySQL / MariaDB: SHOW VIEW runs last, each statement on its own; one that failed changed
  // nothing else.
  if (out.showViewFailed > 0 && out.onlyShowView) {
    return { title: tr("agent.showViewNotGranted"), message: tr("agent.showViewNotGrantedNothingElse"), ok: false, steps: out.steps, partial: false };
  }
  if (out.showViewFailed > 0) return { title: done, message: tr("agent.showViewFailedRestTookEffect"), ok: false, steps: out.steps, partial: false };
  return { flash: done };
}

/** The preview's lines for an account plan: `changes` (what it does), then the columns it leaves
 *  out and the plan's notes, which only explain it and aren't counted as changes. */
export function accountSummary(plan: Pick<AccountPlan, "narrowed" | "notes">, changes: string[]): { text: string; drop: boolean; note?: boolean }[] {
  const narrowed =
    plan.narrowed.length > 0
      ? [tr("agent.onlyNonSensitiveColumnsGranted", { narrowedCount: plan.narrowed.length, narrowed: plan.narrowed.slice(0, 6).join(tr("common.listSep")), ellipsis: plan.narrowed.length > 6 ? "…" : "" })]
      : [];
  return [...changes.map((text) => ({ text, drop: false })), ...[...narrowed, ...plan.notes].map((text) => ({ text, drop: false, note: true }))];
}
