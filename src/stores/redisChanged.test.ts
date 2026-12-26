// After keys change outside the sidebar (a restore, its undo, a console
// command), the key lists already loaded are read again, so the group counts are right.
import { describe, expect, it, vi } from "vitest";

const server = vi.hoisted(() => ({ keys: [] as string[], scans: [] as number[] }));

vi.mock("@/lib/api", async (real) => ({
  ...(await real<typeof import("@/lib/api")>()),
  api: {
    redisScan: async (_id: string, req: { db: number }) => {
      server.scans.push(req.db);
      return { keys: server.keys.map((key) => ({ key, type: "string" })), cursor: "0" };
    },
    redisDatabases: async () => [{ index: 5, keys: server.keys.length }],
  },
}));
vi.stubGlobal("window", { setTimeout: () => 0 });

const { useConnections, schemasKey } = await import("./connections");
const { keyTree } = await import("@/lib/redis");

describe("Redis keys changed elsewhere", () => {
  it("rescan the loaded lists and the counts", async () => {
    server.keys = ["wc2:a", "wc2:b", "wc2:c"];
    const c = useConnections.getState();
    await c.scanKeys("r", "db5");
    const group = () => keyTree(useConnections.getState().redisKeys[schemasKey("r", "db5")].keys, ":").folders[0]?.count ?? 0;
    expect(group()).toBe(3);

    // A restore's undo deletes two keys.
    server.keys = ["wc2:a"];
    server.scans = [];
    await useConnections.getState().redisChanged("r");
    expect(server.scans).toEqual([5]);
    expect(group()).toBe(1);
    expect(useConnections.getState().redisDbs.r).toEqual([{ index: 5, keys: 1 }]);
  });

  it("leave databases never opened alone", async () => {
    server.scans = [];
    await useConnections.getState().redisChanged("other");
    expect(server.scans).toEqual([]);
  });
});
