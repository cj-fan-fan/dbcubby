// @vitest-environment happy-dom
// Stop and Run share one place in the toolbar of the SQL editor, the MongoDB editor and the
// scheduled tasks (立即运行). Run comes back as soon as what ran stops, so a second click meant for
// Stop (a double-click, or one after the statement ended on its own) used to land on Run and run
// the statement again. Now Run lets mouse clicks pass for a moment after it comes back; shortcuts,
// Return and Space, and Run right after a tab is opened or shown act at once. The press is held
// too: a second click doesn't take the focus from the editor (Return there would run it again),
// in WebView2 (a pressed button takes the focus) and in WKWebView (the focus leaves where it was).
// Run All and 跳过并继续 are held the same way.
import { forwardRef, useImperativeHandle, useRef } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { type Browser, button, change, click, fakeClock, hasButton, keyClick, mount, press, release, releaseElsewhere, setBrowser, settle, unmountAll, wait } from "@/test/clicks";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => null) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

// CodeMirror and the resizable panels need a real layout: stand-ins that can take the focus and
// run, as the editors' ⌘↵ does.
const editorRun = vi.hoisted(() => ({ current: null as null | (() => void) }));
vi.mock("@/components/editor/SqlEditor", () => ({
  SqlEditor: forwardRef(function SqlEditor({ onRun }: { onRun: () => void }, ref) {
    const box = useRef<HTMLTextAreaElement>(null);
    editorRun.current = onRun;
    useImperativeHandle(ref, () => ({
      collect: () => ({ statements: [{ sql: "UPDATE t SET n = n + 1", from: 0 }] }),
      collectAll: () => ({ statements: [{ sql: "UPDATE t SET n = n + 1", from: 0 }] }),
      focus: () => box.current?.focus(),
      revealError: () => {},
      currentText: () => "",
      statements: () => [],
    }));
    return <textarea ref={box} data-testid="editor" />;
  }),
}));
vi.mock("@/components/editor/MongoEditor", () => ({
  MongoEditor: forwardRef(function MongoEditor({ onRun }: { onRun: () => void }, ref) {
    const box = useRef<HTMLTextAreaElement>(null);
    editorRun.current = onRun;
    useImperativeHandle(ref, () => ({
      collect: () => [{ text: "db.t.updateMany({}, {$inc: {n: 1}})", from: 0 }],
      focus: () => box.current?.focus(),
      revealError: () => {},
      currentText: () => "",
    }));
    return <textarea ref={box} data-testid="editor" />;
  }),
}));
vi.mock("react-resizable-panels", () => ({
  Group: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
  Panel: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
  Separator: () => <div />,
}));
// The grids draw on a canvas.
vi.mock("@/components/grid/QueryResultGrid", () => ({ QueryResultGrid: () => <div data-testid="grid" /> }));
vi.mock("@/components/grid/ResultGrid", () => ({ ResultGrid: () => <div data-testid="grid" /> }));
// The MongoDB check before running: nothing to ask about here.
vi.mock("@/components/run/runCheck", () => ({ confirmMongo: async () => true }));

import { setDict } from "@/i18n";
import zh from "@/i18n/zh";
import { runCommand } from "@/lib/commands";
import { useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";

const RUN = "执行";
const STOP = "停止";

beforeEach(() => {
  fakeClock();
  setDict("zh", zh);
});
afterEach(() => {
  unmountAll();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

/** The button at Run/Stop's place: the toolbar's first. */
const place = (box: HTMLElement) => box.querySelector("button")!;

type Calls = { runs: number; cancels: number };

/** A tab of `kind` in the store, its view mounted as the app shows it (following the store).
 *  Running it counts and stays running until `end()`; Stop counts and ends it (as the server
 *  does when it stops the statement). */
async function setup(kind: "query" | "mongo") {
  const calls: Calls = { runs: 0, cancels: 0 };
  const id = "c1_tab";
  const conn = { id: "c1", name: "c1", kind: kind === "mongo" ? "mongodb" : "postgres", environment: "dev" };
  useConnections.setState({ configs: [conn], status: { c1: { state: "connected" } }, databases: { c1: ["d"] } } as never);
  const base = { id, connId: "c1", title: "q", database: "d", running: false, cancelling: false, results: [], activeResult: 0, lastRun: null, error: null, explain: null, showPlan: false, loadingMore: false };
  const tab =
    kind === "query"
      ? { ...base, kind, sql: "UPDATE t SET n = n + 1", commitMode: "auto", tx: null, txBusy: false, txNotice: null, pending: null, resultEdits: [], saving: false, saveError: null, saved: null }
      : { ...base, kind, text: "db.t.updateMany({}, {$inc: {n: 1}})", unsaved: 0, sessionId: null, view: "table" };
  const setRunning = (running: boolean) => useTabs.setState((s) => ({ tabs: s.tabs.map((t) => (t.id === id ? ({ ...t, running } as never) : t)) }));
  useTabs.setState({
    tabs: [tab as never],
    activeId: id,
    run: async () => {
      calls.runs++;
      setRunning(true);
    },
    runMongo: async () => {
      calls.runs++;
      setRunning(true);
    },
    cancel: async () => {
      calls.cancels++;
      setRunning(false);
    },
  } as never);
  const View =
    kind === "query"
      ? (await import("@/components/tabs/QueryTabView")).QueryTabView
      : (await import("@/components/mongo/MongoQueryView")).MongoQueryView;
  function Live({ active = true }: { active?: boolean }) {
    const t = useTabs((s) => s.tabs.find((x) => x.id === id));
    return t ? <View tab={t as never} active={active} /> : null;
  }
  return { calls, Live, start: () => change(() => setRunning(true)), end: () => change(() => setRunning(false)) };
}

/** Runs what the editor collects, as clicking Run would; Mongo's goes through a check first. */
async function clickRun(box: HTMLElement, detail = 1) {
  click(place(box), detail);
  await settle();
}

describe.each(["query", "mongo"] as const)("Run after Stop, %s editor", (kind) => {
  it("a click soon after Stop is pressed doesn't run it again; one after a second does", async () => {
    const { calls, Live, start } = await setup(kind);
    const { box } = mount(<Live />);
    start();
    expect(place(box).textContent).toContain(STOP);
    click(place(box));
    expect(calls.cancels).toBe(1);
    expect(place(box).textContent).toContain(RUN);
    // The second click of a double-click on Stop, then one half a second later.
    wait(100);
    await clickRun(box, 2);
    wait(400);
    await clickRun(box);
    expect(calls.runs).toBe(0);
    wait(500);
    await clickRun(box);
    expect(calls.runs).toBe(1);
  });

  it("a click soon after it ended on its own doesn't run it again; one after a second does", async () => {
    const { calls, Live, start, end } = await setup(kind);
    const { box } = mount(<Live />);
    start();
    end();
    wait(100);
    await clickRun(box);
    wait(400);
    await clickRun(box);
    expect(calls.runs).toBe(0);
    wait(500);
    await clickRun(box);
    expect(calls.runs).toBe(1);
  });

  it("a double-click on Run runs a quick statement once", async () => {
    const { calls, Live, end } = await setup(kind);
    const { box } = mount(<Live />);
    await clickRun(box, 1);
    expect(calls.runs).toBe(1);
    // It ends a few milliseconds later; the second click comes after that.
    wait(5);
    end();
    wait(150);
    await clickRun(box, 2);
    expect(calls.runs).toBe(1);
    expect(hasButton(RUN, box)).toBe(true);
  });

  it("Stop and Run are different elements: a press on Stop released on Run isn't a click on Run", async () => {
    const { Live, start, end } = await setup(kind);
    const { box } = mount(<Live />);
    start();
    const stop = place(box);
    press(stop);
    end();
    const run = place(box);
    expect(run.textContent).toContain(RUN);
    expect(run).not.toBe(stop);
    expect(stop.isConnected).toBe(false);
  });

  it("the focus goes back to the editor when Stop goes, so Return or Space doesn't run it again", async () => {
    const { calls, Live, start } = await setup(kind);
    const { box } = mount(<Live />);
    start();
    // Windows gives a clicked button the focus.
    const stop = place(box);
    stop.focus();
    click(stop);
    expect(document.activeElement).toBe(box.querySelector('[data-testid="editor"]'));
    expect(calls.runs).toBe(0);
  });

  it("the shortcut runs at once after Stop, from the editor and from elsewhere", async () => {
    const { calls, Live, start } = await setup(kind);
    const { box } = mount(<Live />);
    start();
    click(place(box));
    change(() => editorRun.current!());
    await settle();
    expect(calls.runs).toBe(1);
    // Stopped again; ⌘↵ outside the editor goes through the command.
    click(place(box));
    wait(200);
    change(() => runCommand("run"));
    await settle();
    expect(calls.runs).toBe(2);
  });

  it("Return or Space on Run (a click without a mouse) runs at once after Stop", async () => {
    const { calls, Live, start } = await setup(kind);
    const { box } = mount(<Live />);
    start();
    click(place(box));
    keyClick(place(box));
    await settle();
    expect(calls.runs).toBe(1);
  });

  it("Run clicked right after the tab is opened or shown runs", async () => {
    const { calls, Live } = await setup(kind);
    const first = mount(<Live active={false} />);
    await clickRun(first.box);
    expect(calls.runs).toBe(1);
    first.unmount();

    const { calls: again, Live: Live2 } = await setup(kind);
    const view = mount(<Live2 active={false} />);
    view.rerender(<Live2 active />);
    await clickRun(view.box);
    expect(again.runs).toBe(1);
  });
});

describe("reading the rest of the rows, SQL editor", () => {
  it("加载更多 and 全部加载 come back where Stop was: a click soon after doesn't read on; one after a second does", async () => {
    const { Live } = await setup("query");
    // A result's chart looks for a favorite of its statement: none.
    const { useFavorites } = await import("@/stores/favorites");
    useFavorites.setState({ list: [], loaded: true });
    const loads: boolean[] = [];
    const setLoading = (loadingMore: false | "all") => useTabs.setState((s) => ({ tabs: s.tabs.map((t) => ({ ...t, loadingMore }) as never) }));
    change(() =>
      useTabs.setState((s) => ({
        tabs: s.tabs.map((t) => ({ ...t, results: [{ columns: [{ name: "id" }], rows: [["1"]], hasMore: true, isQuery: true, sql: "SELECT id FROM t" }], loadingMore: "all" }) as never),
        loadMore: async (_id: string, all?: boolean) => {
          loads.push(!!all);
        },
        stopLoadAll: () => setLoading(false),
      })),
    );
    const { box } = mount(<Live />);
    const stop = button("已加载 1 行 · 停止", box);
    click(stop);
    expect(stop.isConnected).toBe(false);
    wait(100);
    click(button("全部加载", box), 2);
    wait(400);
    click(button("已加载 1 行 · 加载更多", box));
    expect(loads).toEqual([]);
    wait(500);
    click(button("全部加载", box));
    expect(loads).toEqual([true]);
  });
});

describe("Run Now after Stop, scheduled tasks", () => {
  const task = (id: string, name: string) => ({
    id,
    name,
    enabled: true,
    connId: "c1",
    kind: "postgres",
    connName: "c1",
    prod: false,
    running: false,
    action: { type: "backup", database: "d", structureOnly: false, gzip: false },
    schedule: { type: "daily", hour: 3, minute: 0 },
    nextRun: null,
    last: null,
    output: null,
    problems: [],
    needsConfirm: false,
  });

  async function setupTasks() {
    const calls = { runs: 0, cancels: 0 };
    const { scheduleApi } = await import("@/lib/schedule");
    vi.spyOn(scheduleApi, "list").mockResolvedValue([task("t1", "nightly"), task("t2", "weekly")] as never);
    vi.spyOn(scheduleApi, "detail").mockResolvedValue(null as never);
    vi.spyOn(scheduleApi, "runNow").mockImplementation(async () => {
      calls.runs++;
    });
    vi.spyOn(scheduleApi, "cancel").mockImplementation(async () => {
      calls.cancels++;
      return true;
    });
    const { useSchedule } = await import("@/stores/schedule");
    useConnections.setState({ configs: [{ id: "c1", name: "c1", kind: "postgres", environment: "dev" }] } as never);
    const SchedulesTabView = (await import("@/components/schedule/SchedulesTabView")).default;
    const tab = { id: "s", kind: "schedules", title: "定时任务", focus: "t1", connId: "" };
    const view = mount(<SchedulesTabView tab={tab as never} active />);
    await settle();
    const running = (ids: string[]) => change(() => useSchedule.setState({ running: ids.map((taskId) => ({ taskId })) } as never));
    const runButton = () => button(hasButton("立即运行", view.box) ? "立即运行" : STOP, view.box);
    return { calls, view, running, runButton, useSchedule };
  }

  it("a click soon after Stop doesn't run it again, nor soon after it ended; one after a second does", async () => {
    const { calls, running, runButton } = await setupTasks();
    running(["t1"]);
    click(runButton());
    await settle();
    expect(calls.cancels).toBe(1);
    running([]);
    wait(100);
    click(runButton(), 2);
    wait(400);
    click(runButton());
    await settle();
    expect(calls.runs).toBe(0);
    wait(500);
    click(runButton());
    await settle();
    expect(calls.runs).toBe(1);

    // It ended on its own.
    running(["t1"]);
    running([]);
    wait(100);
    click(runButton());
    wait(400);
    click(runButton());
    await settle();
    expect(calls.runs).toBe(1);
    wait(500);
    click(runButton());
    await settle();
    expect(calls.runs).toBe(2);
  });

  it("Stop and 立即运行 are different elements", async () => {
    const { running, runButton } = await setupTasks();
    running(["t1"]);
    const stop = runButton();
    press(stop);
    running([]);
    expect(runButton()).not.toBe(stop);
    expect(stop.isConnected).toBe(false);
  });

  it("choosing another task that isn't running doesn't hold its 立即运行", async () => {
    const { calls, view, running, runButton } = await setupTasks();
    running(["t1"]);
    const row = Array.from(view.box.querySelectorAll("span")).find((e) => e.textContent === "weekly")!;
    click(row);
    await settle();
    click(runButton());
    await settle();
    expect(calls.runs).toBe(1);
  });
});

// What the second click does to the focus. A press while Run holds keeps it where it is; outside
// the moment the browser moves it as usual (a click has to end what an input method composes).
describe.each([
  ["query", "webview2"],
  ["query", "wkwebview"],
  ["mongo", "webview2"],
  ["mongo", "wkwebview"],
] as [("query" | "mongo"), Browser][])("the focus after a second click, %s editor, %s", (kind, browser) => {
  beforeEach(() => setBrowser(browser));
  const editorOf = (box: HTMLElement) => box.querySelector<HTMLTextAreaElement>('[data-testid="editor"]')!;

  it.each([200, 600])("two clicks on Stop %d ms apart: nothing runs, and the focus is in the editor", async (gap) => {
    const { calls, Live, start } = await setup(kind);
    const { box } = mount(<Live />);
    editorOf(box).focus();
    start();
    click(place(box));
    expect(calls.cancels).toBe(1);
    expect(document.activeElement).toBe(editorOf(box));
    wait(gap);
    await clickRun(box, gap < 500 ? 2 : 1);
    expect(calls.runs).toBe(0);
    expect(document.activeElement).toBe(editorOf(box));
  });

  it("a double-click on Run runs a quick statement once, and the focus is in the editor", async () => {
    const { calls, Live, end } = await setup(kind);
    const { box } = mount(<Live />);
    editorOf(box).focus();
    await clickRun(box, 1);
    expect(calls.runs).toBe(1);
    wait(5);
    end();
    wait(150);
    await clickRun(box, 2);
    expect(calls.runs).toBe(1);
    expect(document.activeElement).toBe(editorOf(box));
  });

  it("pressed while it holds and released after: no run; the next click runs", async () => {
    const { calls, Live, start } = await setup(kind);
    const { box } = mount(<Live />);
    editorOf(box).focus();
    start();
    click(place(box));
    wait(100);
    press(place(box));
    expect(document.activeElement).toBe(editorOf(box));
    wait(800);
    release(place(box));
    await settle();
    expect(calls.runs).toBe(0);
    await clickRun(box);
    expect(calls.runs).toBe(1);
  });

  it("pressed while it holds and dragged off: Return or Space runs at once, and so does the next click", async () => {
    const { calls, Live, start, end } = await setup(kind);
    const { box } = mount(<Live />);
    editorOf(box).focus();
    start();
    click(place(box));
    wait(100);
    press(place(box));
    releaseElsewhere();
    expect(document.activeElement).toBe(editorOf(box));
    keyClick(place(box));
    await settle();
    expect(calls.runs).toBe(1);
    end();
    wait(1000);
    await clickRun(box);
    expect(calls.runs).toBe(2);
  });
});

describe.each(["webview2", "wkwebview"] as Browser[])("Run All, %s", (browser) => {
  beforeEach(() => setBrowser(browser));

  it("a double-click runs everything once; a quick run leaves the focus in the editor", async () => {
    const { calls, Live, end } = await setup("query");
    const { box } = mount(<Live />);
    const editor = box.querySelector<HTMLTextAreaElement>('[data-testid="editor"]')!;
    editor.focus();
    const all = button("全部执行", box);
    click(all);
    await settle();
    expect(calls.runs).toBe(1);
    // Greyed while it runs, the same element: within a frame it is back, with the focus on it in WebView2.
    wait(5);
    end();
    expect(document.activeElement).toBe(editor);
    wait(150);
    click(button("全部执行", box), 2);
    await settle();
    expect(calls.runs).toBe(1);
    expect(document.activeElement).toBe(editor);
    wait(1000);
    click(button("全部执行", box));
    await settle();
    expect(calls.runs).toBe(2);
  });
});

describe("跳过并继续, statements stopped at an error", () => {
  it("a double-click skips one; when the next fails at once the second click doesn't skip it unread; a click a second later does", async () => {
    const { Live } = await setup("query");
    const skips: number[] = [];
    const statements = [1, 2, 3, 4].map((n) => ({ sql: `UPDATE t SET n = ${n}`, from: n * 30 }));
    const stopAt = (failed: number) => ({ statements, failed, results: [] });
    const setTab = (patch: object) => useTabs.setState((s) => ({ tabs: s.tabs.map((t) => ({ ...t, ...patch }) as never) }));
    change(() =>
      useTabs.setState((s) => ({
        tabs: s.tabs.map((t) => ({ ...t, pending: stopAt(0) }) as never),
        skipAndContinue: async () => {
          const p = (useTabs.getState().tabs[0] as unknown as { pending: { failed: number } }).pending;
          skips.push(p.failed);
          setTab({ running: true, pending: null });
        },
      })),
    );
    const { box } = mount(<Live />);
    wait(2000);
    click(button("跳过并继续", box));
    await settle();
    expect(skips).toEqual([0]);
    // The next statement fails at once: the bar is back, its button where it was.
    wait(5);
    change(() => setTab({ running: false, pending: stopAt(1) }));
    wait(150);
    click(button("跳过并继续", box), 2);
    await settle();
    expect(skips).toEqual([0]);
    wait(1000);
    click(button("跳过并继续", box));
    await settle();
    expect(skips).toEqual([0, 1]);
  });
});
