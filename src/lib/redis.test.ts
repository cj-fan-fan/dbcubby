import { describe, expect, it } from "vitest";

import { escapeGlob, orderNodes, slotRanges } from "./redis";
import type { RedisNode } from "./types";

function node(p: Partial<RedisNode>): RedisNode {
  return { role: "master", address: "", slots: [], slotCount: 0, link: "connected", flags: [], reachable: true, current: false, ...p };
}

describe("escapeGlob", () => {
  it("takes pattern characters literally", () => {
    expect(escapeGlob("user:")).toBe("user:");
    expect(escapeGlob("a*b?c[d]e\\f")).toBe("a\\*b\\?c\\[d\\]e\\\\f");
  });
});

describe("slotRanges", () => {
  it("joins ranges and single slots", () => {
    expect(slotRanges([[0, 5460], [10923, 10923]])).toBe("0-5460, 10923");
    expect(slotRanges([])).toBe("");
  });
});

describe("orderNodes", () => {
  it("puts replicas under their master, masters by slot, sentinels last", () => {
    const list = [
      node({ role: "sentinel", address: "s:26379" }),
      node({ role: "replica", address: "r2", master: "m2" }),
      node({ address: "m2", slots: [[5461, 10922]] }),
      node({ role: "replica", address: "orphan", master: "gone" }),
      node({ address: "m1", slots: [[0, 5460]] }),
      node({ role: "replica", address: "r1", master: "m1" }),
    ];
    expect(orderNodes(list).map((x) => `${x.child ? "  " : ""}${x.node.address}`)).toEqual([
      "m1",
      "  r1",
      "m2",
      "  r2",
      "orphan",
      "s:26379",
    ]);
  });
});
