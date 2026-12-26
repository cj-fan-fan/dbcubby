// @vitest-environment node
// 1.17.0 Windows walk, list 10: quitting with unsaved changes had the focus on Save (Return wrote
// them), with an open transaction on Cancel. Both on Cancel now.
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

import { chooseTxEnd, TxChoiceHost } from "./TxChoiceDialog";
import { chooseUnsaved, UnsavedHost } from "./UnsavedDialog";

const buttons = (html: string) => [...html.matchAll(/<button([^>]*)>([^<]*)</g)].map(([, attrs, text]) => ({ text, first: attrs.includes("data-safe-choice") }));

describe("the questions asked before quitting", () => {
  it("both put the keyboard on Cancel", () => {
    void chooseUnsaved("退出", [{ title: "订单", connName: "测试库", database: "shop", count: 1, prod: false }]);
    void chooseTxEnd("退出", [{ title: "查询 1", connName: "测试库", database: "shop", statements: 1, startedAt: null, failed: false, prod: false }]);
    expect(buttons(renderToStaticMarkup(<UnsavedHost />))).toEqual([
      { text: "取消", first: true },
      { text: "放弃改动", first: false },
      { text: "保存", first: false },
    ]);
    expect(buttons(renderToStaticMarkup(<TxChoiceHost />))).toEqual([
      { text: "取消", first: true },
      { text: "回滚", first: false },
      { text: "提交", first: false },
    ]);
  });
});
