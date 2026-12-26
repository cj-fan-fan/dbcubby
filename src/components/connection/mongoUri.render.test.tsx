// @vitest-environment node
// 1.15.2 (scan, batch 4): a user name with an incomplete % in a MongoDB connection string
// (`ad%min`, or `me%40mail.com` with a character deleted) made decodeURIComponent throw while the
// form was rendering, and the whole window went white. The form renders, and switching to the host
// form keeps the name as typed.
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { mongoUriName, parseMongoUri } from "@/lib/mongoUri";

vi.mock("zustand", async (original) => {
  const zustand = await original<typeof import("zustand")>();
  const { createStore } = await import("zustand/vanilla");
  const { useSyncExternalStore } = await import("react");
  type Init = import("zustand").StateCreator<unknown>;
  const make = (init: Init) => {
    const api = createStore<unknown>()(init);
    const use = (select = (s: unknown) => s) =>
      useSyncExternalStore(api.subscribe, () => select(api.getState()), () => select(api.getState()));
    return Object.assign(use, api);
  };
  return { ...zustand, create: (init?: Init) => (init ? make(init) : make) };
});

vi.mock("@/components/ui/dialog", async (original) => {
  const ui = await original<typeof import("@/components/ui/dialog")>();
  const { Content } = await import("@radix-ui/react-dialog");
  return { ...ui, DialogContent: ({ children }: { children: ReactNode }) => <Content>{children}</Content> };
});

// The switches of the form, to press them without a DOM.
const pressed: { value: string; onChange: (v: string) => void }[] = [];
vi.mock("./formBits", async (original) => {
  const bits = await original<typeof import("./formBits")>();
  return {
    ...bits,
    Segmented: (p: Parameters<typeof bits.Segmented>[0]) => {
      pressed.push(p as (typeof pressed)[number]);
      return <bits.Segmented {...p} />;
    },
  };
});

const USERS = ["ad%min", "a%4b%", "%E7%94"];

describe("a connection string with an incomplete %", () => {
  it.each(USERS)("the form shows %s and switches to the host form", async (user) => {
    const { useUi } = await import("@/stores/ui");
    const { ConnectionDialog } = await import("./ConnectionDialog");
    const uri = `mongodb://${user}@db.example:27018/shop`;
    useUi.setState({
      connectionDialog: "",
      connectionPrefill: { source: "paste", config: { kind: "mongodb", uri } },
    } as never);
    pressed.length = 0;
    const html = renderToStaticMarkup(<ConnectionDialog />);
    expect(html).toContain(uri);
    expect(html).toContain(`${user}@db.example`);
    const method = pressed.find((p) => p.value === "uri");
    expect(method).toBeDefined();
    expect(() => method?.onChange("host")).not.toThrow();
    expect(parseMongoUri(uri)).toMatchObject({ user, host: "db.example", port: 27018, database: "shop" });
  });

  it("a valid one is still decoded", () => {
    expect(mongoUriName("mongodb+srv://me%40mail.com:x@h/db")).toBe("me@mail.com@h");
    expect(parseMongoUri("mongodb://%E7%94%A8@h/%E5%BA%93")).toMatchObject({ user: "用", database: "库" });
    expect(parseMongoUri("mongodb://u@h/a%b")).toMatchObject({ database: "a%b" });
  });
});
