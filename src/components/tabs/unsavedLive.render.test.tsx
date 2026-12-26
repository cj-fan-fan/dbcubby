// @vitest-environment node
// The question about unsaved changes (closing a tab or the window, quitting, disconnecting) asked
// while a save is still in progress: the counts follow it, the question goes away by itself once
// nothing is left unsaved, and stays when the save failed.
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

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
vi.mock("@/components/ui/dialog", async (original) => {
  const ui = await original<typeof import("@/components/ui/dialog")>();
  const { Content } = await import("@radix-ui/react-dialog");
  return { ...ui, DialogContent: ({ children }: { children: ReactNode }) => <Content>{children}</Content> };
});

import { chooseUnsaved, type ShowUnsaved, type UnsavedTab, UnsavedHost } from "./UnsavedDialog";

const tab = (title: string, count: number): UnsavedTab => ({ title, connName: "测试库", database: "shop", count, prod: false });
const shown = () => renderToStaticMarkup(<UnsavedHost />);
/** Whether the promise has settled, without waiting for it. */
const settled = async (p: Promise<unknown>) => Promise.race([p.then(() => true), new Promise((r) => setTimeout(() => r(false), 10))]);

describe("the question about unsaved changes", () => {
  it("follows the counts while it is open", async () => {
    let show: ShowUnsaved = () => {};
    const choice = chooseUnsaved("关闭窗口", [tab("订单", 3), tab("客户", 1)], (s) => ((show = s), () => {}));
    expect(shown()).toContain("2 个表的 4 处改动还没有保存");
    // The save of 订单 ended: only 客户 is left.
    show([tab("客户", 1)]);
    expect(shown()).toContain("1 处改动还没有保存");
    expect(shown()).not.toContain("订单");
    expect(await settled(choice)).toBe(false);
  });

  it("closes by itself and lets the action go on once nothing is left", async () => {
    let show: ShowUnsaved = () => {};
    let stopped = 0;
    const choice = chooseUnsaved("退出", [tab("订单", 2)], (s) => ((show = s), () => void stopped++));
    expect(shown()).toContain("2 处改动还没有保存");
    show(null);
    expect(await choice).toBe("saved");
    expect(shown()).toBe("");
    expect(stopped).toBe(1);
  });

  it("stays as it was when the save failed (nothing is reported)", async () => {
    const choice = chooseUnsaved("断开连接", [tab("订单", 2)], () => () => {});
    expect(await settled(choice)).toBe(false);
    expect(shown()).toContain("2 处改动还没有保存");
  });

  it("stops following when another question takes its place, and that one isn't touched", async () => {
    let show: ShowUnsaved = () => {};
    let stopped = 0;
    const first = chooseUnsaved("关闭标签页", [tab("订单", 2)], (s) => ((show = s), () => void stopped++));
    const second = chooseUnsaved("退出", [tab("客户", 5)]);
    expect(await first).toBe("cancel");
    expect(stopped).toBe(1);
    show(null);
    expect(shown()).toContain("5 处改动还没有保存");
    expect(await settled(second)).toBe(false);
  });
});
