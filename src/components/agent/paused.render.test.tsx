// @vitest-environment node
// 1.18.0: a pause lasts over a restart and an update, so what the backend says at the start has to
// look as it does right after pausing: in the status bar, and with the way back in the list there.
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, beforeAll, expect, it, vi } from "vitest";

import { AgentChip } from "@/components/agent/AgentChip";
import AgentPopover from "@/components/agent/AgentPopover";
import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import type { AgentStatus } from "@/lib/agent";
import { useAgent } from "@/stores/agent";

vi.mock("zustand", async (original) => {
  const zustand = await original<typeof import("zustand")>();
  const { createStore } = await import("zustand/vanilla");
  const { useSyncExternalStore } = await import("react");
  type Init = import("zustand").StateCreator<unknown>;
  const make = (init: Init) => {
    const api = createStore<unknown>()(init);
    const use = (select = (s: unknown) => s) => useSyncExternalStore(api.subscribe, () => select(api.getState()), () => select(api.getState()));
    return Object.assign(use, api);
  };
  return { ...zustand, create: (init?: Init) => (init ? make(init) : make) };
});
vi.mock("react-dom", async (original) => ({ ...(await original<typeof import("react-dom")>()), createPortal: (what: unknown) => what }));

const status: AgentStatus = { enabled: true, listening: true, paused: false, socket: "", clients: [], pending: 0, lastCallAt: null, openConnections: 1, error: null, throttled: [], pauseNote: null };
const anchor = { getBoundingClientRect: () => ({ right: 0, top: 0 }) } as unknown as HTMLElement;
const shown = (s: Partial<AgentStatus>) => {
  useAgent.setState({ status: { ...status, ...s } });
  return { chip: renderToStaticMarkup(<AgentChip />), list: renderToStaticMarkup(<AgentPopover anchor={anchor} onClose={() => {}} />) };
};

beforeAll(() => {
  vi.stubGlobal("window", { innerWidth: 800, innerHeight: 600 });
  vi.stubGlobal("document", { body: null, documentElement: {} });
});
afterEach(() => setDict("zh", zh));

it("says that agent access is paused, and how to resume it", () => {
  const { chip, list } = shown({ paused: true });
  expect(chip).toContain(">agent 已暂停<");
  expect(chip).toContain('aria-label="agent 已暂停"');
  expect(list).toContain("所有 agent 访问已暂停");
  expect(list).toContain("恢复 agent 访问");
  expect(list).toContain("退出再打开、更新以后也还是暂停的");
  setDict("en", en);
  const e = shown({ paused: true });
  expect(e.chip).toContain('aria-label="Agent paused"');
  expect(e.list).toContain("Resume Agent Access");
});

it("says when the pause may not last", () => {
  const why = "已经暂停。但是没能记下来，重新打开 DBCubby 以后可能不再暂停：磁盘满了";
  expect(shown({ paused: true, pauseNote: why }).list).toContain(why);
  const { chip, list } = shown({});
  expect(chip).not.toContain("已暂停");
  expect(chip).toContain('aria-label="AI agent 状态"');
  expect(list).toContain("暂停所有 agent 访问");
  expect(list).not.toContain("没能记下来");
});
