// @vitest-environment node
// 1.15.1: the note about the new name and the AI tools that still start the old path, in both
// languages. Whatever the state, nothing offers to delete the old app.
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, beforeEach, describe, expect, it, vi } from "vitest";

import { claudeGone, StaleRegistration } from "@/components/agent/AgentSettings";
import RenamedBanner from "@/components/layout/RenamedBanner";
import type { ClientsInfo, Registered } from "@/lib/agent";
import { useConnections } from "@/stores/connections";
import { renamedShown, type RenamedView, useRenamed } from "@/stores/renamed";
import { useUi } from "@/stores/ui";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict } from "@/i18n";

const calls: string[] = [];
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (cmd: string) => {
    calls.push(cmd);
    return Promise.resolve(null);
  },
}));
vi.mock("zustand", async (original) => {
  const zustand = await original<typeof import("zustand")>();
  const { createStore } = await import("zustand/vanilla");
  const { useSyncExternalStore } = await import("react");
  type Init = import("zustand").StateCreator<unknown>;
  const make = (init: Init) => {
    const api = createStore<unknown>()(init);
    const use = (select = (s: unknown) => s) =>
      useSyncExternalStore(api.subscribe, () => select(api.getState()), () => select(api.getState()));
    return Object.assign(use, api);
  };
  return { ...zustand, create: (init?: Init) => (init ? make(init) : make) };
});

const OLD = "/Applications/DB Client.app";
const view = (v: Partial<RenamedView>): RenamedView => ({ oldName: "DB Client", paths: [], tools: [], running: false, ...v });
const reg = (r: Partial<Registered>): Registered => ({ tool: "codex", file: "/Users/x/.codex/config.toml", server: "dbclient", project: null, program: `${OLD}/Contents/MacOS/db-client`, state: "oldApp", simple: true, ...r });
const info = (i: Partial<ClientsInfo>) => ({ program: "/Applications/DBCubby.app/Contents/MacOS/db-client", installed: true, devBuild: false, claudePath: "/usr/local/bin/claude", ...i }) as ClientsInfo;

beforeEach(() => {
  setDict("zh", zh);
  useConnections.setState({ appInfo: { name: "DBCubby", drivers: [] } as never });
});
afterAll(() => setDict("zh", zh));

describe("the note about the new name", () => {
  it.each(["zh", "en"] as const)("says it, shows the old app, and names the AI tools first (%s)", (l) => {
    setDict(l, l === "zh" ? zh : en);
    useRenamed.setState({ view: view({ paths: [OLD], tools: ["claudeCode", "codex"] }) });
    const html = renderToStaticMarkup(<RenamedBanner />);
    expect(html).toContain(l === "zh" ? "DB Client 已经改名为 DBCubby" : "DB Client is now called DBCubby");
    expect(html).toContain(OLD);
    expect(html).toContain(l === "zh" ? "在访达中显示" : "Show in Finder");
    expect(html).toContain(l === "zh" ? "Claude Code、Codex" : "Claude Code, Codex");
    expect(html).not.toMatch(/>删除<|>Delete</);
  });

  it("shows nothing without an old app, and the warning alone while it is open", () => {
    expect(renamedShown(null)).toBe(false);
    expect(renamedShown(view({}))).toBe(false);
    expect(renamedShown(view({ running: true }))).toBe(true);
    useRenamed.setState({ view: view({ running: true }) });
    const html = renderToStaticMarkup(<RenamedBanner />);
    expect(html).toContain("旧的 DB Client 也开着");
    expect(html).not.toContain("在访达中显示");
  });

  it("closing it is kept, and doesn't hide the warning", () => {
    useRenamed.setState({ view: view({ paths: [OLD], running: true }) });
    useRenamed.getState().dismiss();
    expect(calls).toContain("renamed_dismiss");
    expect(useRenamed.getState().view).toEqual(view({ running: true }));
    useRenamed.getState().setRunning(false);
    expect(renamedShown(useRenamed.getState().view)).toBe(false);
  });
});

it("「去更新」 asks for the registrations; any other way into the settings starts at the top", () => {
  const ui = useUi.getState();
  ui.openSettings("agent", "clients");
  expect(useUi.getState()).toMatchObject({ settings: "agent", settingsSpot: "clients" });
  ui.openSettings("agent");
  expect(useUi.getState().settingsSpot).toBeNull();
  ui.openSettings("agent", "clients");
  ui.closeSettings();
  expect(useUi.getState()).toMatchObject({ settings: null, settingsSpot: null });
});

describe("an AI tool with an old path", () => {
  const html = (r: Partial<Registered>, i: Partial<ClientsInfo> = {}) => renderToStaticMarkup(<StaleRegistration reg={reg(r)} info={info(i)} busy={false} onUpdate={() => {}} />);

  it("says whether it still works, with 「更新」", () => {
    expect(html({})).toMatch(/Codex 登记的还是改名前的旧应用.*现在还能用.*更新…/s);
    expect(html({ state: "missing" })).toMatch(/已经不在了.*现在连不上数据库.*更新…/s);
    expect(html({ state: "other" })).toContain("放在别处的另一份应用");
    setDict("en", en);
    expect(html({ state: "missing" })).toMatch(/is gone.*Update…/s);
  });

  it("says what to do by hand where it can't change the file", () => {
    const t = html({ simple: false });
    expect(t).toContain("这一条要自己改：打开 /Users/x/.codex/config.toml");
    expect(t).not.toContain("更新…");
    expect(html({ tool: "claudeCode" }, { claudePath: null })).not.toContain("更新…");
  });

  it("gives two commands for a project's own registration, and nothing else", () => {
    const t = html({ tool: "claudeCode", server: "my-db", project: "/p q", file: "/Users/x/.claude.json" });
    expect(t).toContain("进入文件夹 /p q");
    expect(t).toContain("/usr/local/bin/claude mcp remove --scope local my-db<");
    expect(t).toContain("/usr/local/bin/claude mcp add --scope local my-db -- /Applications/DBCubby.app/Contents/MacOS/db-client --mcp<");
    expect(t).not.toMatch(/更新…|要自己改|\.claude\.json/);
    expect(html({ tool: "claudeCode", project: "/p" }, { claudePath: null })).toContain(">claude mcp remove --scope local dbclient<");
    // With settings of its own the commands would lose them: the file instead, and only that.
    const own = html({ tool: "claudeCode", project: "/p", simple: false });
    expect(own).toContain("这一条要自己改");
    expect(own).not.toContain("--scope local");
  });

  it("only points out a path it can't place", () => {
    for (const l of ["zh", "en"] as const) {
      setDict(l, l === "zh" ? zh : en);
      const t = html({ state: "mentioned", server: "", program: "", simple: false });
      expect(t).toContain(l === "zh" ? "/Users/x/.codex/config.toml 里还提到旧应用的路径，请看一下还有没有用" : "/Users/x/.codex/config.toml also mentions the old app’s path");
      expect(t).not.toMatch(/更新|要自己改|登记|Update|by hand/);
    }
  });

  it("doesn't say 「已添加」 for a program that is gone", () => {
    const gone = (r: Partial<Registered>) => claudeGone(info({ registered: [reg({ tool: "claudeCode", state: "missing", ...r })] }));
    expect(gone({})).toBe(true);
    for (const r of [{ state: "oldApp" }, { project: "/p" }, { server: "other" }, { tool: "codex" }] as Partial<Registered>[]) expect(gone(r)).toBe(false);
  });

  it("offers no update from a copy outside the Applications folder or a development build", () => {
    expect(html({}, { installed: false })).not.toContain("更新…");
    expect(html({}, { devBuild: true })).not.toContain("更新…");
  });
});
