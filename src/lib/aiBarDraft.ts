// When the AI bar of a query tab holds something a language switch would lose or send again
// (1.10.0). Everything in the bar lives in the component, and a switch re-mounts the UI.
import type { AiTask } from "@/lib/ai";

export interface AiBarState {
  task: AiTask;
  /** A request (or the plan it needs first) is on its way. */
  running: boolean;
  /** An answer is shown. */
  done: boolean;
  /** The answer's SQL is in the editor as a diff, not accepted yet. */
  pending: boolean;
  /** What is typed in the question line. */
  question: string;
  /** Earlier rounds of the conversation. */
  turns: number;
}

/**
 * `true`: block a switch. 帮我改 / 解释 / 为什么慢 start by themselves when the bar mounts, so
 * re-mounting would ask (and pay) again; ⌘I holds the question, the conversation and the answer.
 */
export function aiBarHoldsWork(s: AiBarState): boolean {
  if (s.task !== "generate") return true;
  return s.running || s.done || s.pending || s.question.trim() !== "" || s.turns > 0;
}

/**
 * The bar went away (closed, tab closed, re-mounted by a language switch): a request on its
 * way is cancelled, and one still being prepared (EXPLAIN first) is not sent (`mounted`).
 */
export function stopOnUnmount(
  refs: { mounted: { current: boolean }; runningId: { current: string | null } },
  cancel: (requestId: string) => void,
): void {
  refs.mounted.current = false;
  const id = refs.runningId.current;
  refs.runningId.current = null;
  if (id) cancel(id);
}
