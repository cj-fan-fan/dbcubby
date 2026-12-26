// Quitting while exports run (1.15.2): the backend is asked which jobs there are, since the
// page may have been loaded again after they started.
import { beforeEach, describe, expect, it, vi } from "vitest";

import { setDict } from "@/i18n";
import zh from "@/i18n/zh";

const calls: string[] = [];
let running: unknown[] = [];
let left: unknown[][] = [];
vi.mock("@tauri-apps/api/core", async (original) => ({
  ...(await original<object>()),
  invoke: async (cmd: string) => {
    calls.push(cmd);
    if (cmd === "transfer_running") return running;
    if (cmd === "transfer_stop_all") return left.shift() ?? [];
    return null;
  },
}));
const asked: { title: string; message: string; detail?: string; summary?: string | null }[] = [];
let answers: boolean[] = [];
vi.mock("@/components/ui/confirm", () => ({
  confirmAction: async (o: (typeof asked)[number]) => {
    asked.push(o);
    return answers.shift() ?? false;
  },
}));

import { stopTransfersBeforeQuit, useTransfers } from "./transfers";

const csv = { jobId: "j1", writes: "/tmp/all.csv", reads: null, generates: null };

beforeEach(() => {
  calls.length = asked.length = 0;
  running = [];
  left = [];
  answers = [];
  useTransfers.setState({ jobs: [] });
  setDict("zh", zh);
});

describe("quitting while an export runs", () => {
  it("asks though this page knows of no job, and waits for the backend", async () => {
    running = [csv];
    answers = [true];
    expect(await stopTransfersBeforeQuit()).toBe(true);
    expect(asked).toHaveLength(1);
    expect(asked[0].detail).toContain("/tmp/all.csv");
    expect(calls).toEqual(["transfer_running", "transfer_stop_all"]);
  });
  it("Cancel stops nothing", async () => {
    running = [csv];
    answers = [false];
    expect(await stopTransfersBeforeQuit()).toBe(false);
    expect(calls).toEqual(["transfer_running"]);
  });
  it("nothing running: not asked", async () => {
    expect(await stopTransfersBeforeQuit()).toBe(true);
    expect(asked).toHaveLength(0);
  });
  it("one that doesn't stop in time: names the incomplete file and asks again", async () => {
    running = [csv];
    left = [[csv]];
    answers = [true, false];
    expect(await stopTransfersBeforeQuit()).toBe(false);
    expect(asked[1].detail).toBe("/tmp/all.csv");
    expect(asked[1].message).toContain("不完整");
  });
  it("says it changes data only when something besides files is written", async () => {
    const sql = { jobId: "j2", writes: null, reads: "/tmp/a.sql", generates: null };
    const summaries = async (jobs: unknown[], stuck: unknown[]) => {
      asked.length = 0;
      running = jobs;
      left = [stuck];
      answers = [true, false];
      await stopTransfersBeforeQuit();
      return asked.map((a) => a.summary);
    };
    expect(await summaries([csv], [csv])).toEqual([null, null]);
    expect(await summaries([csv, sql], [csv, sql])).toEqual([undefined, undefined]);
    // The import stopped, the export didn't.
    expect(await summaries([csv, sql], [csv])).toEqual([undefined, null]);
    useTransfers.setState({ jobs: [{ id: "local-1", kind: "import", title: "导入 a", done: null, startError: null } as never] });
    expect((await summaries([csv], [csv]))[0]).toBeUndefined();
  });
  it("one still starting is asked about and stopped once it is there", async () => {
    const job = { id: "local-1", kind: "export", title: "导出 orders", done: null, startError: null } as never;
    useTransfers.setState({ jobs: [job] });
    answers = [true];
    setTimeout(() => useTransfers.setState({ jobs: [{ ...(job as object), id: "j2", done: { ok: false } } as never] }), 120);
    expect(await stopTransfersBeforeQuit()).toBe(true);
    expect(asked[0].detail).toBe("导出 orders");
    expect(calls.filter((c) => c === "transfer_stop_all").length).toBeGreaterThan(1);
  });
});
