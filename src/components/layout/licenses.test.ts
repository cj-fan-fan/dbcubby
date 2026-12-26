// @vitest-environment node
// 开源组件 (2.0.0): reachable on both systems, macOS from the 帮助 menu (src-tauri/src/menu.rs) and
// Windows from 关于, and the command opens the dialog.
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it, vi } from "vitest";

import en from "@/i18n/en";
import zh from "@/i18n/zh";

vi.mock("@tauri-apps/api/core", async (original) => ({ ...(await original<object>()), invoke: async () => null }));

const read = (f: string) => readFileSync(join(process.cwd(), f), "utf8");

describe("开源组件", () => {
  it("is in the macOS 帮助 menu", () => {
    const menu = read("src-tauri/src/menu.rs").split("#[cfg(test)]")[0];
    expect(menu).toMatch(/let licenses = item\("open_source_licenses", trs!\(MENU_OPEN_SOURCE\), None\)\?;/);
    expect(menu).toMatch(/Submenu::with_items\(app, trs!\(MENU_HELP\), true, &\[[^\]]*&licenses[^\]]*\]\)/);
    expect(read("src-tauri/src/i18n/msg/menu.rs")).toContain(`MENU_OPEN_SOURCE: "${zh.licenses.title}", "${en.licenses.title}";`);
  });

  it("is a button in the Windows 关于 dialog", () => {
    const about = read("src/components/layout/AboutDialog.tsx");
    expect(about).toContain("useUi.getState().setLicensesOpen(true)");
    expect(about).toContain('tr("licenses.title")');
  });

  it("opens the dialog from the menu", async () => {
    const { runCommand } = await import("@/lib/commands");
    const { useUi } = await import("@/stores/ui");
    expect(useUi.getState().licensesOpen).toBe(false);
    runCommand("open_source_licenses");
    expect(useUi.getState().licensesOpen).toBe(true);
    useUi.getState().setLicensesOpen(false);
  });
});
