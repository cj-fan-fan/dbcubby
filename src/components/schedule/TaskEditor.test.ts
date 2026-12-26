// @vitest-environment node
// 1.12.0: new script tasks skip what can't be backed up; tasks saved before 1.12.0
// have no requireBackup and keep running as before.
import { describe, expect, it } from "vitest";

import type { Action } from "@/lib/schedule";
import { defaultAction } from "./TaskEditor";

describe("script task backups", () => {
  it("new script tasks default to requireBackup on", () => {
    const a = defaultAction("postgres", "script", "app");
    expect(a.type).toBe("script");
    expect(a.type === "script" && a.requireBackup).toBe(true);
  });
  it("a task saved by 1.11.0 reads as off", () => {
    const old = JSON.parse('{"type":"script","source":{"type":"file","path":"/x.sql"},"continueOnError":false,"dangers":[]}') as Action;
    expect(old.type === "script" && (old.requireBackup ?? false)).toBe(false);
  });
});
