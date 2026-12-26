// @vitest-environment happy-dom
// Elsewhere too, the button that starts something comes back where Stop was as soon as it stops:
// 重新查找 (find in a database), 开始体检 (health check), 立即快照 (backups), 让 AI 写 (the Q&A
// description of a database), Run in the Redis console, and the close button of a finished task
// in the task panel. A second click meant for Stop used to start it again (or close the card
// before what it said about the stop was read). Now those buttons let mouse clicks pass for a
// moment after Stop goes, as Run does in the SQL editor. Their press doesn't take the focus then
// either (in WebView2 it would, and Return would then do what the click didn't).
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { button, change, click, fakeClock, keyClick, mount, settle, unmountAll, wait } from "@/test/clicks";

/** The backend: what each command answers (null when not listed), and every call made. */
const backend = vi.hoisted(() => ({
  calls: [] as string[],
  answers: {} as Record<string, (args: Record<string, unknown>) => unknown>,
  listeners: new Map<string, Set<(e: { payload: unknown }) => void>>(),
}));
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string, args: Record<string, unknown>) => {
    backend.calls.push(cmd);
    return backend.answers[cmd] ? backend.answers[cmd](args ?? {}) : null;
  }),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, f: (e: { payload: unknown }) => void) => {
    const set = backend.listeners.get(name) ?? new Set();
    set.add(f);
    backend.listeners.set(name, set);
    return () => set.delete(f);
  }),
}));

/** An event from the backend. */
function emit(name: string, payload: unknown) {
  change(() => {
    for (const f of backend.listeners.get(name) ?? []) f({ payload });
  });
}
const called = (cmd: string) => backend.calls.filter((c) => c === cmd).length;

/** Types `text` into an input as the keyboard does (React reads the input event). */
function type(input: HTMLInputElement, text: string) {
  change(() => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, text);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

import { setDict } from "@/i18n";
import zh from "@/i18n/zh";
import { useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";
import { useTransfers } from "@/stores/transfers";

beforeEach(() => {
  fakeClock();
  setDict("zh", zh);
  backend.calls = [];
  backend.answers = {};
  useConnections.setState({ configs: [{ id: "c1", name: "c1", kind: "sqlite", environment: "dev", path: "/tmp/a.db" }], status: { c1: { state: "connected" } }, databases: { c1: ["main"] } } as never);
});
afterEach(() => {
  unmountAll();
  backend.listeners.clear();
  useTransfers.setState({ jobs: [] });
  vi.useRealTimers();
});

/** A click soon after `appears` (as the second of a double-click, and half a second later) does
 *  nothing and doesn't give it the focus; one a second after it does `cmd`. */
async function heldThenTaken(again: () => HTMLElement, cmd: () => number) {
  const before = cmd();
  wait(100);
  click(again(), 2);
  await settle();
  expect(document.activeElement).not.toBe(again());
  wait(400);
  click(again());
  await settle();
  expect(cmd()).toBe(before);
  expect(document.activeElement).not.toBe(again());
  wait(500);
  click(again());
  await settle();
  expect(cmd()).toBe(before + 1);
}

describe("the button that starts again, right after Stop", () => {
  it("find in a database: 重新查找", async () => {
    backend.answers.find_start = () => "job1";
    const { useFind } = await import("@/stores/find");
    useFind.setState({ target: { connId: "c1", database: null, schema: null }, seq: 1 } as never);
    const FindPanel = (await import("@/components/find/FindPanel")).default;
    mount(<FindPanel />);
    await settle();
    type(document.querySelector("input")!, "42");
    click(button("查找"));
    await settle();
    expect(called("find_start")).toBe(1);
    click(button("停止"));
    await settle();
    emit("find-progress", { job: "job1", event: { type: "end", stopped: true } });
    await heldThenTaken(() => button("重新查找"), () => called("find_start"));
  });

  it("health check: 开始体检", async () => {
    let running: string | null = "h1";
    backend.answers.health_load = () => ({ file: null, project: false, running });
    backend.answers.health_start = () => "h2";
    const HealthTabView = (await import("@/components/health/HealthTabView")).default;
    mount(<HealthTabView tab={{ id: "h", kind: "health", connId: "c1", title: "体检" } as never} active />);
    await settle();
    click(button("停止"));
    await settle();
    expect(called("health_cancel")).toBe(1);
    running = null;
    emit("health-progress", { connId: "c1", run: null });
    await settle();
    await heldThenTaken(() => button("开始体检"), () => called("health_start"));
  });

  it("backups: 立即快照, once the snapshot is found stopped", async () => {
    let running = true;
    backend.answers.backup_policy_get = () => ({ policy: { mode: "off" }, legacy: false, running, provider: null });
    backend.answers.backup_list = () => [];
    backend.answers.backup_drift_log = () => [];
    backend.answers.backup_usage = () => ({});
    backend.answers.backup_snapshot_now = () => new Promise(() => {});
    const BackupTabView = (await import("@/components/backup/BackupTabView")).default;
    mount(<BackupTabView tab={{ id: "b", kind: "backup", connId: "c1", title: "备份", table: null, focus: null, focusNonce: 0 } as never} active />);
    await settle();
    expect(button("停止")).toBeTruthy();
    // Looked at again every second while it runs.
    running = false;
    wait(1000);
    await settle();
    await heldThenTaken(() => button("立即快照"), () => called("backup_snapshot_now"));
  });

  it("the Q&A description of a database: 让 AI 写", async () => {
    let fail: (e: unknown) => void = () => {};
    backend.answers.qa_overview = () =>
      new Promise((_ok, no) => {
        fail = no;
      });
    const { OverviewDialog } = await import("@/components/qa/QaTabView");
    const info = { conn: { aiSeesResults: false, overviewSamples: false }, autoRun: false, production: false, kind: "sqlite", source: null, sourceError: null, send: "schema", claudeFound: false };
    mount(<OverviewDialog connId="c1" database={null} kind="sqlite" info={info as never} onClose={() => {}} />);
    click(button("让 AI 写"));
    await settle();
    expect(called("qa_overview")).toBe(1);
    click(button("停止"));
    await settle();
    change(() => fail({ kind: "query", code: "CANCELLED", message: "stopped" }));
    await settle();
    await heldThenTaken(() => button("让 AI 写"), () => called("qa_overview"));
  });

  it("the Redis console: Run, with a new line typed while the last one ran", async () => {
    const runs: string[] = [];
    const tab = { id: "r", kind: "redisConsole", connId: "c1", title: "控制台", db: 0, busy: true, sessionId: "s1", status: null };
    useConnections.setState({ configs: [{ id: "c1", name: "c1", kind: "redis", environment: "dev" }] } as never);
    useTabs.setState({
      tabs: [tab as never],
      activeId: "r",
      session: async (_id: string, f: (sid: string) => unknown) => {
        runs.push("run");
        return f("s1");
      },
    } as never);
    const { RedisConsoleView } = await import("@/components/redis/RedisConsoleView");
    function Live() {
      const t = useTabs((s) => s.tabs.find((x) => x.id === "r"));
      return t ? <RedisConsoleView tab={t as never} active /> : null;
    }
    mount(<Live />);
    type(document.querySelector("input")!, "GET k2");
    click(button("停止"));
    await settle();
    expect(called("cancel")).toBe(1);
    change(() => useTabs.setState((s) => ({ tabs: s.tabs.map((t) => ({ ...t, busy: false }) as never) })));
    await heldThenTaken(() => button("执行"), () => runs.length);
  });

  it("the task panel: the close button of a task just stopped", async () => {
    const job = { id: "j1", kind: "export", title: "导出 orders", connName: "c1", path: "/tmp/orders.csv", startedAt: Date.now(), progress: null, done: null, startError: null, cancelling: false };
    useTransfers.setState({
      jobs: [job],
      cancel: (id: string) =>
        useTransfers.setState((s) => ({ jobs: s.jobs.map((j) => (j.id === id ? { ...j, done: { jobId: id, ok: false, cancelled: true, summary: null, error: null } } : j)) })),
    } as never);
    const { TransferPanel } = await import("@/components/transfer/TransferPanel");
    mount(<TransferPanel />);
    click(button("停止"));
    const close = () => document.querySelector<HTMLButtonElement>('button[title="关闭"]')!;
    await heldThenTaken(close, () => (useTransfers.getState().jobs.length === 0 ? 1 : 0));
  });

  it("Return or Space on it (a click without a mouse) starts again at once", async () => {
    let running: string | null = "h1";
    backend.answers.health_load = () => ({ file: null, project: false, running });
    backend.answers.health_start = () => "h2";
    const HealthTabView = (await import("@/components/health/HealthTabView")).default;
    mount(<HealthTabView tab={{ id: "h", kind: "health", connId: "c1", title: "体检" } as never} active />);
    await settle();
    click(button("停止"));
    running = null;
    emit("health-progress", { connId: "c1", run: null });
    await settle();
    keyClick(button("开始体检"));
    await settle();
    expect(called("health_start")).toBe(1);
  });
});
