import { beforeEach, describe, expect, it, vi } from "vitest";

import type { ConnectionConfig } from "@/lib/types";

const backend = vi.hoisted(() => ({ configs: [] as unknown[], typed: [] as string[], connect: vi.fn() }));

vi.mock("@/lib/api", async (real) => ({
  ...(await real<typeof import("@/lib/api")>()),
  api: {
    listConnections: async () => backend.configs,
    typedPasswords: async () => backend.typed,
    connectionMissingFiles: async () => ({}),
    connect: backend.connect,
    disconnect: async () => {},
  },
}));
vi.stubGlobal("window", { setTimeout: () => 0 });

const { useConnections } = await import("./connections");

const conn = (host: string) => ({ id: "c", name: "shop", kind: "postgres", host, savePassword: false }) as unknown as ConnectionConfig;

/** Connects, answering the password question with `pw`: whether it was asked. */
async function connect(pw: string): Promise<boolean> {
  let asked = false;
  const stop = useConnections.subscribe((s) => {
    if (s.passwordPrompt && !asked) {
      asked = true;
      s.passwordPrompt.resolve(pw);
    }
  });
  await useConnections.getState().connect("c");
  stop();
  await useConnections.getState().disconnect("c", { force: true });
  return asked;
}

describe("a password typed for this run", () => {
  beforeEach(() => {
    backend.connect.mockReset().mockImplementation(async () => {
      backend.typed = ["c"];
      return { serverVersion: "1", databases: [] };
    });
  });
  it("is asked for again once the backend forgot it with the old address", async () => {
    backend.configs = [conn("a")];
    await useConnections.getState().reloadConfigs();
    expect(await connect("one")).toBe(true);
    expect(await connect("one")).toBe(false);
    // Saved with another name: still known.
    await useConnections.getState().reloadConfigs();
    expect(await connect("one")).toBe(false);
    // Saved, or imported, with another address.
    backend.configs = [conn("b")];
    backend.typed = [];
    await useConnections.getState().reloadConfigs();
    expect(await connect("two")).toBe(true);
    expect(backend.connect).toHaveBeenLastCalledWith("c", "two");
  });
});
