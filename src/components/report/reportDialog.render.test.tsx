// @vitest-environment node
// 1.18.0: 打开反馈页面 in 报告问题. The page is public: that is said beside the button, in both
// languages, and the window asks for the page by name, with nothing of the report's.
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, describe, expect, it, vi } from "vitest";

import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict } from "@/i18n";
import { openSitePage, reportFile } from "@/lib/report";
import { useUi } from "@/stores/ui";

const calls = vi.hoisted(() => [] as [string, unknown][]);
vi.mock("@tauri-apps/api/core", async (original) => ({ ...(await original<object>()), invoke: async (c: string, a: unknown) => void calls.push([c, a]) }));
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

describe("the feedback page in Report a Problem", () => {
  afterAll(() => setDict("zh", zh));

  it("says it is public and what not to post, in both languages", async () => {
    const { default: ReportDialog } = await import("./ReportDialog");
    useUi.getState().setReportOpen(true);
    const html = renderToStaticMarkup(<ReportDialog />);
    expect(html).toContain("打开反馈页面");
    for (const w of ["所有人都看得见", "密码", "连接地址", "真实数据"]) expect(html).toContain(w);
    setDict("en", en);
    const out = renderToStaticMarkup(<ReportDialog />);
    expect(out).toContain("Open Feedback Page");
    for (const w of ["Everyone can read", "passwords", "connection addresses", "real data"]) expect(out).toContain(w);
  });

  it("asks for the page by name and sends nothing else", async () => {
    calls.length = 0;
    await openSitePage("feedback");
    expect(calls).toEqual([["open_site_page", { page: "feedback" }]]);
  });

  it("the save panel offers a .txt file", () => {
    expect(reportFile("DBCubby", "文本文件", new Date(2026, 11, 21))).toEqual({
      defaultPath: "DBCubby-report-2026-12-21.txt",
      filters: [{ name: "文本文件", extensions: ["txt"] }],
    });
  });
});
