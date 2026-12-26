import { describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));
vi.mock("@/lib/api", () => ({ api: {} }));

import { registerGridActions, registerTabActions, tabActions } from "@/lib/commands";

describe("tab actions", () => {
  it("a result grid adds its commands without hiding the editor's (⇧⌘D, menu 执行)", () => {
    const stopEditor = registerTabActions("t1", { currentText: () => "SELECT 1", run: () => {} });
    const command = vi.fn();
    const stopGrid = registerGridActions("t1", { command, locate: () => {} });
    const a = tabActions("t1");
    expect(a?.currentText?.()).toBe("SELECT 1");
    expect(a?.run).toBeTypeOf("function");
    a?.table?.command("add_row");
    expect(command).toHaveBeenCalledWith("add_row");
    stopGrid();
    expect(tabActions("t1")?.table).toBeUndefined();
    expect(tabActions("t1")?.currentText?.()).toBe("SELECT 1");
    stopEditor();
    expect(tabActions("t1")).toBeUndefined();
  });
});
