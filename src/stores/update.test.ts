// 1.18.0: installing asks what quitting asks, in the same order, after the package has passed and
// before anything is replaced; staying changes nothing.
import { beforeEach, expect, it, vi } from "vitest";

import { setDict } from "@/i18n";
import zh from "@/i18n/zh";

const calls: string[] = [];
let answers: Record<string, unknown> = {};
let onState: () => Promise<void> = async () => {};
vi.mock("@tauri-apps/api/core", async (original) => ({
  ...(await original<object>()),
  invoke: async (cmd: string) => {
    if (cmd === "update_state") {
      await onState();
      return answers.state;
    }
    calls.push(cmd);
    if (cmd in answers) {
      const a = answers[cmd];
      if (a instanceof Error) throw a;
      return a;
    }
    return null;
  },
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));
const step = (name: string) => async (_?: unknown, action?: string) => {
  calls.push(action ? `${name}: ${action}` : name);
  return answers[name] ?? true;
};
vi.mock("@/stores/transfers", async (original) => ({ ...(await original<object>()), stopTransfersBeforeQuit: () => step("transfers")() }));
vi.mock("@/stores/schedule", async (original) => ({ ...(await original<object>()), stopSchedulesBeforeQuit: () => step("schedules")() }));
vi.mock("@/lib/openTabsStart", () => ({ flushOpenTabs: () => step("flush")(), startOpenTabs: () => {} }));

import { afterQuitQuestions } from "@/lib/quit";
import type { UpdateView } from "@/lib/update";
import { useTabs } from "@/stores/tabs";
import { useUpdate } from "./update";

const view = (v: Partial<UpdateView>) => ({ enabled: true, phase: "idle", found: null, offer: false, problem: null, outcome: null, ...v }) as UpdateView;

beforeEach(() => {
  setDict("zh", zh);
  calls.length = 0;
  answers = { state: view({}), update_prepare: true, update_install: true };
  onState = async () => {};
  useUpdate.setState({ view: null, open: false, error: null });
  useTabs.setState({ resolveUnsaved: step("unsaved") as never, refreshTx: (async () => void calls.push("refresh")) as never, resolveOpenTx: step("transactions") as never });
});

it("says once that the last installation went well; one that didn’t stays until it is closed", async () => {
  answers.state = view({ outcome: { installed: false, to: "1.19.0", why: "x" } });
  await useUpdate.getState().reload();
  expect(calls).toEqual([]);
  answers.state = view({ outcome: { installed: true, to: "1.19.0", why: null } });
  await useUpdate.getState().reload();
  await useUpdate.getState().reload();
  expect(calls).toEqual(["update_shown"]);
  expect(useUpdate.getState().view?.outcome?.to).toBe("1.19.0");
});

it("prepares, asks everything, keeps the tabs, then installs", async () => {
  await useUpdate.getState().install();
  expect(calls).toEqual(["update_prepare", "unsaved: 安装更新", "refresh", "transactions: 安装更新", "transfers", "schedules", "flush", "update_install"]);
});

it("asks nothing when the package can’t be installed", async () => {
  answers.update_prepare = false;
  await useUpdate.getState().install();
  expect(calls).toEqual(["update_prepare"]);
});

it.each([
  ["unsaved", ["unsaved: 安装更新"]],
  ["transactions", ["unsaved: 安装更新", "refresh", "transactions: 安装更新"]],
  ["transfers", ["unsaved: 安装更新", "refresh", "transactions: 安装更新", "transfers"]],
  ["schedules", ["unsaved: 安装更新", "refresh", "transactions: 安装更新", "transfers", "schedules"]],
])("staying at the question about %s installs nothing", async (at, asked) => {
  answers[at] = false;
  await useUpdate.getState().install();
  expect(calls).toEqual(["update_prepare", ...asked, "update_put_back"]);
});

it("says so when a command itself fails, and puts back", async () => {
  answers.update_install = new Error("boom");
  await useUpdate.getState().install();
  expect(calls.at(-1)).toBe("update_put_back");
  expect(useUpdate.getState().error).toContain("boom");
});

it("asks once: ⌘Q during the questions of an update doesn’t start them again", async () => {
  let go: () => void = () => {};
  const wait = new Promise<void>((r) => (go = r));
  const first = afterQuitQuestions("a", () => wait);
  expect(await afterQuitQuestions("b", async () => {})).toBe(false);
  go();
  expect(await first).toBe(true);
  expect(await afterQuitQuestions("c", async () => {})).toBe(true);
});

it("looking opens the window; one that is on its way isn’t looked for again", async () => {
  await useUpdate.getState().check();
  expect(useUpdate.getState().open).toBe(true);
  expect(calls).toEqual(["update_check"]);
  calls.length = 0;
  answers.state = view({ phase: "ready" });
  await useUpdate.getState().check();
  expect(calls).toEqual([]);
});

it("a change while the view is being read is read too", async () => {
  let reads = 0;
  onState = async () => {
    reads++;
    if (reads === 1) void useUpdate.getState().reload(); // told again meanwhile
  };
  await useUpdate.getState().reload();
  expect(reads).toBe(2);
});
