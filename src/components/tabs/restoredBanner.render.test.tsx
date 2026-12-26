// @vitest-environment node
// 1.17.0: a tab that set a user variable used where a
// password goes (`SET @p = '…'`, another tab `CREATE USER x IDENTIFIED BY @p`) comes back with no
// text, `notSaved: "password"` (the backend decides it), and says so in both languages.
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, describe, expect, it, vi } from "vitest";

import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict } from "@/i18n";

vi.mock("@tauri-apps/api/core", async (original) => ({ ...(await original<object>()), invoke: async () => null }));

const tab = { id: "t", kind: "query", title: "t", connId: "c1", sessionId: null, error: null, sql: "", dormant: true, restored: { notSaved: "password" } };

async function html() {
  const { RestoredBanner } = await import("./RestoredTab");
  return renderToStaticMarkup(<RestoredBanner tab={tab as never} />);
}

describe("a restored tab whose text held a password", () => {
  afterAll(() => setDict("zh", zh));

  it("says so in Chinese and in English", async () => {
    setDict("zh", zh);
    expect(await html()).toContain(zh.tabs.restoredPassword);
    setDict("en", en);
    const out = await html();
    expect(out).toContain("This tab had a password in it, so its text wasn");
    expect(out).not.toContain(zh.tabs.restoredPassword);
  });
});
