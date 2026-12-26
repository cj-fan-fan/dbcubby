import { afterEach, describe, expect, it, vi } from "vitest";
import { tr } from "@/i18n";
import { markDraft } from "@/lib/localDrafts";
import { switchBlockers } from "@/lib/switchGuard";
import { type AiBarState, aiBarHoldsWork, stopOnUnmount } from "./aiBarDraft";

// 1.10.0: a language switch re-mounts the UI, and the AI bar keeps everything in the
// component. The switch waits while that would lose work or ask (and pay) again.
const idle: AiBarState = { task: "generate", running: false, done: false, pending: false, question: "", turns: 0 };

describe("AI bar and the language switch", () => {
  afterEach(() => markDraft("ai", null));

  it("lets an empty ⌘I bar go", () => {
    expect(aiBarHoldsWork(idle)).toBe(false);
    expect(aiBarHoldsWork({ ...idle, question: "   " })).toBe(false);
  });

  it.each<[string, Partial<AiBarState>]>([
    ["a request on its way", { running: true }],
    ["an answer shown", { done: true }],
    ["SQL not accepted yet", { pending: true }],
    ["a question not sent", { question: "orders last week" }],
    ["a conversation", { turns: 2 }],
  ])("holds ⌘I with %s", (_, s) => {
    expect(aiBarHoldsWork({ ...idle, ...s })).toBe(true);
  });

  it.each(["fix", "explain", "slow"] as const)("holds %s whenever it is open (it would start again on mount)", (task) => {
    expect(aiBarHoldsWork({ ...idle, task })).toBe(true);
  });

  it("blocks the switch with the bar's label", () => {
    markDraft("ai", tr("settings.draftAiBar", { title: "查询 1" }));
    expect(switchBlockers({ querySelectorAll: () => [] })).toEqual([
      "标签页「查询 1」的 AI 栏（请求进行中，或有没采纳的结果、没发出的问题、对话）",
    ]);
  });

  it("cancels a request on its way when the bar goes away, and one being prepared isn't sent", () => {
    const cancel = vi.fn();
    const refs = { mounted: { current: true }, runningId: { current: "r1" as string | null } };
    stopOnUnmount(refs, cancel);
    expect(cancel).toHaveBeenCalledWith("r1");
    expect(refs).toEqual({ mounted: { current: false }, runningId: { current: null } });
    // Nothing running (or still at EXPLAIN): nothing to cancel, but no request goes out later.
    const idleRefs = { mounted: { current: true }, runningId: { current: null as string | null } };
    stopOnUnmount(idleRefs, cancel);
    expect(cancel).toHaveBeenCalledTimes(1);
    expect(idleRefs.mounted.current).toBe(false);
  });
});
