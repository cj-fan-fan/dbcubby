// 新手界面 (1.15.0): 「用示例库试一试」 after the sample file was deleted gets a
// new file for the same connection; a connection still open on the deleted file is closed
// first, then opened on the new one. Clicked again with the file there: nothing is closed.
import { beforeEach, describe, expect, it, vi } from "vitest";

const sample = { current: { id: "n115_sample", name: "示例库", kind: "sqlite", environment: "dev", filePath: "/x/samples/sample-2.sqlite" } };
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));
vi.mock("@/lib/api", async (original) => {
  const m = await original<typeof import("@/lib/api")>();
  const api = new Proxy(m.api, {
    get: (_t, k) => (k === "noviceSample" ? () => Promise.resolve(sample.current) : () => Promise.resolve(null)),
  });
  return { ...m, api };
});

import { useConnections } from "@/stores/connections";
import { useNovice } from "@/stores/novice";
import { useTabs } from "@/stores/tabs";

import { trySample } from "./SimpleHome";

const g = globalThis as unknown as { window?: unknown };
if (!g.window) g.window = globalThis;

describe("rebuilding the sample", () => {
  const calls: string[] = [];
  beforeEach(() => {
    calls.length = 0;
    useNovice.setState({ sampleConn: "n115_sample" });
    useConnections.setState({
      configs: [{ ...sample.current, filePath: "/x/samples/sample-1.sqlite" } as never],
      status: { n115_sample: { state: "connected" } },
      disconnect: async (id: string) => {
        calls.push(`disconnect ${id}`);
        return true;
      },
      reloadConfigs: async () => {
        calls.push("reload");
      },
      expandConnection: async (id: string) => {
        calls.push(`expand ${id}`);
      },
      setSelected: () => {},
    } as never);
    useTabs.setState({ openQa: () => calls.push("qa") } as never);
  });

  it("a new file: the open connection is closed before it is opened again", async () => {
    await trySample(() => {}, () => {});
    expect(calls).toEqual(["disconnect n115_sample", "reload", "expand n115_sample", "qa"]);
  });

  it("the same file: nothing is closed", async () => {
    useConnections.setState({ configs: [sample.current as never] } as never);
    await trySample(() => {}, () => {});
    expect(calls).toEqual(["reload", "expand n115_sample", "qa"]);
  });

  it("not connected: nothing to close", async () => {
    useConnections.setState({ status: {} } as never);
    await trySample(() => {}, () => {});
    expect(calls).toEqual(["reload", "expand n115_sample", "qa"]);
  });
});

describe("the paste field", () => {
  it("emptying the field clears the red note; a recognized type with a bad port or no host says so", async () => {
    const fs = await import("node:fs");
    const path = await import("node:path");
    const home = fs.readFileSync(path.join(__dirname, "SimpleHome.tsx"), "utf8");
    expect(home).toMatch(/setText\(e\.target\.value\);\s*\/\/[^\n]*\n\s*if \(!e\.target\.value\.trim\(\)\) setNote\(null\);/);
    expect(home).toMatch(/const problem = pasteProblem\(t\);\s*if \(problem\) return setNote\(problem\.kind === "port" \? tr\("novice\.pasteBadPort", \{ port: problem\.port \}\) : tr\("novice\.pasteNoHost"\)\);/);
    // Checked before "doesn't look like a connection string".
    expect(home.indexOf("pasteProblem(t)")).toBeLessThan(home.indexOf('tr("novice.pasteNotRecognized")'));
  });
});
