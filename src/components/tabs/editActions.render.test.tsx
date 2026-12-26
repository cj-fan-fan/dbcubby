// @vitest-environment node
// The change count above the grid says "1 change", not "1 changes".
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, describe, expect, it, vi } from "vitest";

import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict } from "@/i18n";

vi.mock("@tauri-apps/api/core", async (original) => ({ ...(await original<object>()), invoke: async () => null }));

const { EditActions, SaveErrorBanner } = await import("./EditActions");

const bar = (count: number) =>
  renderToStaticMarkup(
    <EditActions busy={false} saving={false} count={count} canUndo canRedo manual={false} onUndo={() => {}} onRedo={() => {}} onPreview={() => {}} onDiscard={() => {}} onSave={() => {}} />,
  ).replace(/<[^>]+>/g, "").replace(/\s+/g, " ");

afterAll(() => setDict("zh", zh));

describe("the edit bar's change count", () => {
  it("is singular for one change in English", () => {
    setDict("en", en as never);
    expect(bar(1)).toContain("1 change");
    expect(bar(1)).not.toContain("1 changes");
    expect(bar(2)).toContain("2 changes");
    expect(bar(1234)).toContain("1,234 changes");
  });

  it("stays as it was in Chinese", () => {
    setDict("zh", zh);
    expect(bar(1)).toContain("1 处改动");
  });
});

// The app's own codes aren't shown, the database's are.
describe("the save error", () => {
  const banner = (code: string, message: string) =>
    renderToStaticMarkup(<SaveErrorBanner err={{ kind: "connection", code, message, inTx: false } as never} onDismiss={() => {}} />).replace(/<[^>]+>/g, "");
  it("leaves out the app's own code", () => {
    setDict("en", en as never);
    const t = banner("CONNECTION_LOST", "The connection to the server was lost");
    expect(t).not.toContain("CONNECTION_LOST");
    expect(t).toContain("The connection to the server was lost");
  });
  it("shows the database's", () => {
    setDict("en", en as never);
    expect(banner("23505", "duplicate key value")).toContain("[23505] duplicate key value");
    expect(banner("1062", "Duplicate entry")).toContain("[1062] Duplicate entry");
    // (Recheck "later" 5: words of the database's own too.)
    expect(banner("SQLITE_CONSTRAINT", "UNIQUE constraint failed")).toContain("[SQLITE_CONSTRAINT] UNIQUE");
    expect(banner("WRONGTYPE", "Operation against a key")).toContain("[WRONGTYPE] Operation");
  });
});
