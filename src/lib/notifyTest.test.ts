import { describe, expect, it } from "vitest";

import { describeNotifyTest, type NotifyTest } from "./notifyTest";

const status = { state: "authorized", alerts: true, style: "banner", center: true, bundleId: "x" };
const t = (o: Partial<NotifyTest>): NotifyTest => ({ outcome: "delivered", asked: false, error: null, status, ...o });

describe("test notification text", () => {
  it("says sent only when the system took it", () => {
    expect(describeNotifyTest(t({}), true)).toMatchObject({ tone: "ok", settings: false });
    for (const outcome of ["denied", "unbundled", "error"] as const) {
      const d = describeNotifyTest(t({ outcome, error: "Notifications are not allowed for this application（UNErrorDomain 1）" }), true);
      expect(d.tone).toBe("bad");
      expect(d.text).toMatch(/^没有发出/);
    }
  });

  it("points to System Settings when notifications are off or quiet", () => {
    expect(describeNotifyTest(t({ outcome: "denied" }), true).settings).toBe(true);
    expect(describeNotifyTest(t({ outcome: "denied", asked: true }), true).text).toContain("刚才");
    const quiet = describeNotifyTest(t({ status: { ...status, style: "none" } }), true);
    expect(quiet).toMatchObject({ tone: "warn", settings: true });
    expect(quiet.text).toContain("不会弹出横幅");
    expect(describeNotifyTest(t({ outcome: "notListed" }), true).settings).toBe(true);
    // The development build cannot fix it in System Settings.
    expect(describeNotifyTest(t({ outcome: "unbundled" }), true).settings).toBe(false);
  });

  it("mentions the switch when failure notifications are off", () => {
    expect(describeNotifyTest(t({}), false).text).toContain("关着的");
    expect(describeNotifyTest(t({}), true).text).not.toContain("关着的");
  });
});
