// @vitest-environment node
// 1.15.0: a locked SQLite file under 怎么办 gets the known cause and 再试一次, not
// 「没能判断原因」 followed by the cause; and the Q&A write card says other rows of the same
// table may change too.
import fs from "node:fs";
import path from "node:path";
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict, tr } from "@/i18n";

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

const esc = (t: string) => t.replace(/&/g, "&amp;").replace(/'/g, "&#x27;").replace(/"/g, "&quot;");

describe("a locked SQLite file under 怎么办", () => {
  it.each(["zh", "en"] as const)("%s: the cause, what to do, and 再试一次", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const { useUi } = await import("@/stores/ui");
    const { useConnections } = await import("@/stores/connections");
    const { default: DiagnosisDialog } = await import("./DiagnosisDialog");
    useConnections.setState({ configs: [{ id: "n115_s", name: "n115_s", kind: "sqlite" } as never] });
    useUi.setState({ diagnosis: { connId: "n115_s", error: { kind: "query", message: "另一个程序正在用这个数据库文件：/x/n115.sqlite", code: "SQLITE_BUSY", data: { sqliteExtended: 5 } } } } as never);
    const html = renderToStaticMarkup(<DiagnosisDialog />);
    expect(html).toContain(esc(tr("plain.fileLocked")));
    expect(html).toContain(esc(tr("plain.fileLockedDo")));
    expect(html).not.toContain(esc(tr("project.diagNone")));
    expect(html).toMatch(/<button[^>]*data-testid="diagnosis-retry"/);
    // Another failure: as before.
    useUi.setState({ diagnosis: { connId: "n115_s", error: { kind: "connection", message: "n115 refused" } } } as never);
    expect(renderToStaticMarkup(<DiagnosisDialog />)).not.toContain('data-testid="diagnosis-retry"');
    setDict("zh", zh);
  });
});

describe("the Q&A write card", () => {
  it("the write card shows the same-table line whenever the count says so", () => {
    const view = fs.readFileSync(path.join(__dirname, "../qa/QaTabView.tsx"), "utf8");
    expect(view).toMatch(/w\?\.counted && w\.sameTable && \([\s\S]{0,160}?tr\("qa\.writeSameTable"\)/);
    expect(tr("qa.writeSameTable")).toContain("这张表里别的行也可能被连带改动");
  });
});
