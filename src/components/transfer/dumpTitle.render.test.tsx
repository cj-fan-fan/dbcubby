// @vitest-environment node
// The dump dialog of a PostgreSQL schema is called "Dump Schema", as the schema's menu item is:
// it exports that one schema, not the database. MySQL / MariaDB and SQLite keep "Dump Database".
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, describe, expect, it, vi } from "vitest";

import type { DbKind } from "@/lib/types";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict, tr } from "@/i18n";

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

async function title(kind: DbKind): Promise<string> {
  const { useConnections } = await import("@/stores/connections");
  const { useTransfers } = await import("@/stores/transfers");
  const { DumpDialog } = await import("./DumpDialog");
  useConnections.setState({ configs: [{ id: "c", name: "c", kind, environment: "dev" } as never] } as never);
  useTransfers.setState({ dumpTarget: { connId: "c", database: "shop", schema: kind === "postgres" ? "app" : null } });
  const html = renderToStaticMarkup(<DumpDialog />);
  return /<h2[^>]*>([^<]*)<\/h2>/.exec(html)?.[1] ?? "";
}

afterAll(() => setDict("zh", zh));

describe("the dump dialog's title", () => {
  it.each(["zh", "en"] as const)("%s", async (lang) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    expect(await title("postgres")).toBe(tr("transfer.dumpSchema"));
    expect(await title("mysql")).toBe(tr("transfer.dumpDatabase"));
    expect(await title("sqlite")).toBe(tr("transfer.dumpDatabase"));
    expect(tr("transfer.dumpSchema")).toBe(lang === "zh" ? "转储 schema" : "Dump Schema");
  });
});
