// Tab titles the app makes itself follow a language switch; titles that are names (a table, a
// renamed new table) stay as they are.
import { beforeEach, describe, expect, it } from "vitest";

import en from "@/i18n/en";
import { setDict, tr } from "@/i18n";
import zh from "@/i18n/zh";

import { useTabs } from "./tabs";

describe("tab titles after a language switch", () => {
  beforeEach(() => {
    setDict("zh", zh);
    useTabs.setState({ tabs: [], activeId: null });
  });

  it("re-translates built-in tab titles", () => {
    useTabs.getState().openAgentActivity();
    useTabs.getState().openSchedules();
    expect(useTabs.getState().tabs.map((t) => t.title)).toEqual([tr("layout.agentActivity"), tr("layout.scheduledTasks")]);
    expect(useTabs.getState().tabs[0].title).toBe(zh.layout.agentActivity);

    setDict("en", en);
    useTabs.getState().retitleTabs();
    expect(useTabs.getState().tabs.map((t) => t.title)).toEqual([en.layout.agentActivity, en.layout.scheduledTasks]);
  });

  it("keeps a title once it was set to something else", () => {
    useTabs.getState().openAgentActivity();
    const id = useTabs.getState().tabs[0].id;
    useTabs.getState().patchTab(id, { title: "orders_archive" });
    expect(useTabs.getState().tabs[0].titleKey).toBeUndefined();

    setDict("en", en);
    useTabs.getState().retitleTabs();
    expect(useTabs.getState().tabs[0].title).toBe("orders_archive");
  });
});
