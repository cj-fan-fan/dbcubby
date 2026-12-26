// @vitest-environment node
// 1.17.0 Windows walk, list 4 and 16: switching the language mounts the views again. A restored
// console line the user had cleared came back, and a line not run yet kept the language from
// being switched, although Settings says what isn't saved is kept (as a SQL draft is).
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it, vi } from "vitest";

import { forgetTabExtras, noteConsoleInput } from "@/lib/openTabs";
import { restoredInputs } from "@/stores/tabs";

import { RedisConsoleView } from "./RedisConsoleView";

vi.mock("@tauri-apps/api/core", async (original) => ({ ...(await original<object>()), invoke: async () => null }));

const tab = { id: "rc", kind: "redisConsole", title: "控制台", connId: "c1", db: 0 };
const shown = () => /<input[^>]*value="([^"]*)"/.exec(renderToStaticMarkup(<RedisConsoleView tab={tab as never} active />))?.[1];

afterEach(() => {
  forgetTabExtras("rc");
  restoredInputs.delete("rc");
});

describe("the Redis console's line when its view is mounted again", () => {
  it("restored: the line it had", () => {
    restoredInputs.set("rc", "GET old");
    expect(shown()).toBe("GET old");
  });

  it("cleared or changed since then: not the restored one", () => {
    restoredInputs.set("rc", "GET old");
    noteConsoleInput("rc", "GET new");
    expect(shown()).toBe("GET new");
    noteConsoleInput("rc", "");
    expect(shown()).toBe("");
  });

  it("typed in a console that was not restored: kept, so it doesn't stop a language switch", async () => {
    noteConsoleInput("rc", "SET k v");
    expect(shown()).toBe("SET k v");
    const { default: src } = await import("./RedisConsoleView?raw");
    expect(src).not.toContain("useLocalDraft");
  });
});
