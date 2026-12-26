// 1.18.0: ⌥⌘U (Alt+U) on SQLite, which has no users, says so instead of doing nothing.
import { beforeEach, expect, it, vi } from "vitest";

import { tr } from "@/i18n";
import { openUsers } from "./commands";
import { useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";

const opened = vi.fn();

beforeEach(() => {
  opened.mockReset();
  useUi.setState({ hint: null });
  useConnections.setState({ configs: [{ id: "s", name: "notes.db", kind: "sqlite" }, { id: "p", name: "shop", kind: "postgres" }] as never, selected: null });
  useTabs.setState({ tabs: [], activeId: null, openUsers: opened });
});

it("SQLite: says it has no users", () => {
  openUsers("s");
  expect(opened).not.toHaveBeenCalled();
  expect(useUi.getState().hint?.text).toBe(tr("tabs.usersNotInSqlite", { name: "notes.db" }));
});

it("no connection to open them for: says to select one", () => {
  openUsers();
  expect(opened).not.toHaveBeenCalled();
  expect(useUi.getState().hint?.text).toBe(tr("tabs.usersPickConnection"));
});

it("the others open as before, with nothing said", () => {
  openUsers("p");
  expect(opened).toHaveBeenCalledWith("p");
  expect(useUi.getState().hint).toBeNull();
});
