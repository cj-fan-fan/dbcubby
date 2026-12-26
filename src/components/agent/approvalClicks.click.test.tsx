// @vitest-environment happy-dom
// Two writes from an AI tool wait in line in the approval window (one per connection, so from
// two connections). Once the first is answered the second takes its place at once, 批准 where it
// was and no longer busy: the second click of a double-click on 批准 used to approve it unread.
// Now 批准 is disabled for a second after a request is shown, from the first time it is drawn,
// for the mouse and the keyboard alike (also when the window pops up as a click lands), and a
// request that took the place of another says so at the top. 拒绝 can be clicked at any time
// and has the focus.
import { useLayoutEffect } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { button, change, click, fakeClock, keyClick, mount, settle, unmountAll, wait } from "@/test/clicks";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => null) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

import ApprovalDialog from "@/components/agent/ApprovalDialog";
import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { agentApi, type ApprovalView } from "@/lib/agent";
import { backupApi } from "@/lib/backup";
import { useAgent } from "@/stores/agent";

const APPROVE = "批准";
const NEXT_ANSWERED = "上一个请求已经答复，这是下一个请求。";
const NEXT_ENDED = "上一个请求没等到答复就结束了，这是下一个请求。";

let answered: { id: number; action: string }[] = [];
beforeEach(() => {
  fakeClock();
  setDict("zh", zh);
  answered = [];
  // As the backend does: the answer goes to the waiting request and the call returns at once.
  vi.spyOn(agentApi, "answer").mockImplementation(async (id, a) => {
    answered.push({ id, action: a.action });
  });
  vi.spyOn(backupApi, "agentPlan").mockResolvedValue(null);
});
afterEach(() => {
  unmountAll();
  useAgent.setState({ approvals: [] });
  setDict("zh", zh);
  vi.restoreAllMocks();
  vi.useRealTimers();
});

function request(id: number, statement: string): ApprovalView {
  const now = Date.now();
  return {
    id,
    connId: `c${id}`,
    connName: `c${id}`,
    kind: "postgres",
    environment: "dev",
    database: "shop",
    statement,
    reason: "r",
    client: "Claude Code",
    estimate: { rows: 1, keys: [], note: null, dryRun: true, undo: { kind: "rollback" } },
    danger: null,
    createdAt: now,
    expiresAt: now + 120_000,
  };
}

const FIRST = "UPDATE accounts SET plan = 'pro' WHERE id = 7";
const SECOND = "DELETE FROM accounts WHERE id = 8";
const shown = () => document.querySelector("pre")?.textContent;
const status = () => document.querySelector('[role="status"]')?.textContent ?? null;
const approve = () => button(APPROVE);
/** The first request taken away without an answer (it ran out of time), as the backend's event does. */
const endFirst = (id: number) => change(() => useAgent.setState((s) => ({ approvals: s.approvals.filter((a) => a.id !== id) })));

describe("the approval window with two requests waiting", () => {
  it("a double-click on 批准 approves only the first; the second says it is the next one, and is approved by a click a second later", async () => {
    change(() => useAgent.setState({ approvals: [request(1, FIRST), request(2, SECOND)] }));
    mount(<ApprovalDialog />);
    // Read for a while before approving.
    wait(3000);
    expect(shown()).toBe(FIRST);
    expect(status()).toBeNull();
    click(approve());
    await settle();
    expect(answered).toEqual([{ id: 1, action: "approve" }]);
    expect(shown()).toBe(SECOND);
    expect(status()).toBe(NEXT_ANSWERED);
    wait(150);
    expect(approve().disabled).toBe(true);
    click(approve(), 2);
    await settle();
    expect(answered).toEqual([{ id: 1, action: "approve" }]);
    expect(useAgent.getState().approvals.map((a) => a.id)).toEqual([2]);
    expect(shown()).toBe(SECOND);
    // Still not half a second later.
    wait(400);
    click(approve());
    await settle();
    expect(answered).toHaveLength(1);
    wait(500);
    expect(approve().disabled).toBe(false);
    click(approve());
    await settle();
    expect(answered).toEqual([
      { id: 1, action: "approve" },
      { id: 2, action: "approve" },
    ]);
  });

  // A slower double-click, or a second click made on purpose because the first looked missed.
  it.each([300, 700])("two clicks %d ms apart approve only the first", async (gap) => {
    change(() => useAgent.setState({ approvals: [request(11, FIRST), request(12, SECOND)] }));
    mount(<ApprovalDialog />);
    wait(3000);
    click(approve());
    await settle();
    wait(gap);
    click(approve());
    await settle();
    expect(answered).toEqual([{ id: 11, action: "approve" }]);
    expect(useAgent.getState().approvals.map((a) => a.id)).toEqual([12]);
  });

  // Not grey only once an effect has run: never drawn enabled for the next request, not even in
  // the first commit (read here as React lays it out, before any effect of the window runs again;
  // the button is the one after 拒绝, its text may still be the last request's then).
  it("批准 is disabled from the first time the next request is drawn", () => {
    const drawn: { statement: string | null | undefined; disabled: boolean }[] = [];
    function Probe() {
      useAgent((s) => s.approvals);
      useLayoutEffect(() => {
        const deny = Array.from(document.querySelectorAll("button")).find((x) => x.textContent?.trim() === "拒绝");
        const b = deny?.nextElementSibling;
        if (b instanceof HTMLButtonElement) drawn.push({ statement: shown(), disabled: b.disabled });
      });
      return null;
    }
    change(() => useAgent.setState({ approvals: [request(21, FIRST), request(22, SECOND)] }));
    mount(
      <>
        <ApprovalDialog />
        <Probe />
      </>,
    );
    wait(3000);
    expect(approve().disabled).toBe(false);
    drawn.length = 0;
    // Not busy with an answer, so nothing else greys it.
    endFirst(21);
    expect(drawn.length).toBeGreaterThan(0);
    expect(drawn.filter((d) => d.statement === SECOND)).toEqual(drawn.map(() => ({ statement: SECOND, disabled: true })));
    wait(1000);
    expect(approve().disabled).toBe(false);
  });

  it("the next request taking the place of one that ran out of time: a click just then doesn't approve it, and it says so", async () => {
    change(() => useAgent.setState({ approvals: [request(4, FIRST), request(5, SECOND)] }));
    mount(<ApprovalDialog />);
    wait(5000);
    endFirst(4);
    expect(shown()).toBe(SECOND);
    expect(status()).toBe(NEXT_ENDED);
    click(approve());
    await settle();
    expect(answered).toEqual([]);
  });

  it("as the window pops up, neither a click nor Return or Space on 批准 approves for a second", async () => {
    mount(<ApprovalDialog />);
    change(() => useAgent.setState({ approvals: [request(3, FIRST)] }));
    expect(approve().disabled).toBe(true);
    click(approve());
    keyClick(approve());
    approve().dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    approve().dispatchEvent(new KeyboardEvent("keydown", { key: " ", bubbles: true, cancelable: true }));
    await settle();
    wait(900);
    keyClick(approve());
    await settle();
    expect(answered).toEqual([]);
    // A window that opened on its own doesn't speak of a previous request.
    expect(status()).toBeNull();
    wait(100);
    keyClick(approve());
    await settle();
    expect(answered).toEqual([{ id: 3, action: "approve" }]);
  });

  it("拒绝 isn't held, and has the focus; also right after the next request takes over", async () => {
    change(() => useAgent.setState({ approvals: [request(6, FIRST), request(7, SECOND)] }));
    mount(<ApprovalDialog />);
    wait(20);
    expect(document.activeElement).toBe(button("拒绝"));
    click(button("拒绝"));
    await settle();
    expect(answered).toEqual([{ id: 6, action: "reject" }]);
    expect(status()).toBe(NEXT_ANSWERED);
    wait(150);
    expect(document.activeElement).toBe(button("拒绝"));
    click(button("拒绝"), 2);
    await settle();
    expect(answered).toEqual([
      { id: 6, action: "reject" },
      { id: 7, action: "reject" },
    ]);
  });
});

// The line at the top, in both languages: only for a request that took the place of another in
// the open window, not for one that comes after the window closed.
describe.each([
  ["zh", zh, NEXT_ANSWERED],
  ["en", en, "The previous request is answered. This is the next one."],
] as const)("%s: the line about the next request", (lang, dict, line) => {
  beforeEach(() => setDict(lang, dict as never));
  const approveLabel = () => (lang === "zh" ? APPROVE : "Approve");

  it("is there when the next request takes the place of the one just answered", async () => {
    change(() => useAgent.setState({ approvals: [request(31, FIRST), request(32, SECOND)] }));
    mount(<ApprovalDialog />);
    wait(3000);
    click(button(approveLabel()));
    await settle();
    expect(shown()).toBe(SECOND);
    expect(status()).toBe(line);
  });

  it("isn't there for a request that comes after the window closed", async () => {
    change(() => useAgent.setState({ approvals: [request(33, FIRST)] }));
    mount(<ApprovalDialog />);
    wait(3000);
    click(button(approveLabel()));
    await settle();
    expect(document.querySelector("pre")).toBeNull();
    wait(200);
    change(() => useAgent.setState({ approvals: [request(34, SECOND)] }));
    expect(shown()).toBe(SECOND);
    expect(status()).toBeNull();
    expect(button(approveLabel()).disabled).toBe(true);
  });
});
