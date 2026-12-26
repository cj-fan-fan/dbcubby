// Saving a table's structure works the plan out on the server first, which may take a moment on
// a server far away. The designer is marked as saving from the click on: a second click or ⌘S
// meanwhile doesn't save again (its DDL used to fail after the first went through, and the
// designer said saving didn't finish and the table was unchanged), and the draft can't change
// under the plan.
// Whatever ends the save early (no plan, a plan with errors, nothing to run) lets it be saved again.
import { beforeEach, describe, expect, it, vi } from "vitest";

import type { Column, DesignPlan, TableDesign } from "@/lib/design";

type Args = Record<string, unknown>;

const calls: { cmd: string; args: Args }[] = [];
let n = 0;
/** Plans wait for `open` while set. */
let gate: { wait: Promise<void>; open: () => void } | null = null;
const hold = () => {
  let open = () => {};
  const wait = new Promise<void>((r) => (open = r));
  gate = { wait, open };
  return gate;
};
/** What the next plans are: one statement to run unless changed. */
let planned: () => DesignPlan;

const col = (name: string): Column => ({ id: `col-${name}`, name, dataType: "bigint", nullable: name !== "id" });
const TABLE: TableDesign = {
  name: "orders",
  comment: null,
  columns: [col("id"), col("total")],
  primaryKey: { name: null, columns: ["col-id"] },
  indexes: [],
  uniques: [],
  checks: [],
  foreignKeys: [],
  options: {},
};
/** The table as the server has it: `TABLE`, then whatever the last save ran. */
let onServer: TableDesign = TABLE;
const plan = (extra: Partial<DesignPlan> = {}): DesignPlan => ({
  statements: [{ sql: "ALTER TABLE orders ADD COLUMN note text", role: "ddl" }] as DesignPlan["statements"],
  changes: [{ text: "add column note", danger: false }],
  notes: [],
  noteKinds: [],
  errors: [],
  needsUsing: [],
  mode: "transaction",
  create: false,
  dangerous: false,
  ...extra,
});

vi.mock("@tauri-apps/api/core", async (original) => ({
  ...(await original<object>()),
  invoke: async (cmd: string, args: Args = {}) => {
    calls.push({ cmd, args });
    switch (cmd) {
      case "list_connections":
        return [{ id: "c1", name: "shop", kind: "postgres", environment: "dev", host: "far.example", savePassword: true }];
      case "connection_places":
        return { c1: { key: "k", database: "shop", label: "shop · far.example:5432" } };
      case "typed_passwords":
        return [];
      case "open_session":
        return `s${++n}`;
      case "design_catalog":
        return { types: [], engines: [], charsets: [], collations: [], tables: [], defaultCharset: null, defaultCollation: null, foreignKeysEnforced: true };
      case "design_load":
        return { design: onServer, stats: { rows: 3, exact: true, bytes: null }, notes: [], serverVersion: "16" };
      case "design_plan":
        await gate?.wait;
        return planned();
      case "design_precheck":
        return [];
      case "design_apply": {
        const request = args.request as { edited: TableDesign };
        onServer = request.edited;
        return { plan: planned(), outcome: { ok: true, steps: [{ sql: "ALTER TABLE …", status: "done" }], error: null, rolledBack: false, elapsedMs: 1 } };
      }
    }
    return null;
  },
}));

/** Every dialog the save opened. */
const dialogs: string[] = [];
vi.mock("@/components/design/dialogs", () => ({
  showPrecheck: async () => true,
  showDesignConfirm: async () => true,
  showDesignResult: async () => void dialogs.push("result"),
  showDdlText: async () => {},
}));
vi.mock("@/components/ui/confirm", async (original) => ({
  ...(await original<object>()),
  confirmAction: async (o: { title: string }) => {
    dialogs.push(o.title);
    return false;
  },
}));

vi.stubGlobal("window", globalThis);
const tick = () => new Promise((r) => setTimeout(r, 20));
const applies = () => calls.filter((c) => c.cmd === "design_apply");

beforeEach(async () => {
  const { useTabs } = await import("./tabs");
  const { useConnections } = await import("./connections");
  const { useDesign } = await import("./design");
  gate = null;
  planned = () => plan();
  onServer = TABLE;
  calls.length = 0;
  dialogs.length = 0;
  useTabs.setState({ tabs: [], activeId: null });
  useDesign.setState({ byTab: {} });
  useConnections.setState({ configs: [], places: {}, status: {}, tables: {}, schemas: {}, databases: {}, expanded: {} });
  await useConnections.getState().reloadConfigs();
  useConnections.setState({ status: { c1: { state: "connected" } } });
});

/** A designer on `orders`, loaded, with a column added to the draft and its plan shown. */
async function designer() {
  const { useTabs } = await import("./tabs");
  const design = await import("./design");
  useTabs.getState().openDesign("c1", { database: "shop", schema: "public", name: "orders" });
  const id = useTabs.getState().tabs.find((t) => t.kind === "design")!.id;
  await design.loadDesign(id);
  design.editDesign(id, (t) => ({ ...t, columns: [...t.columns, col("note")] }));
  await tick();
  await tick();
  calls.length = 0;
  return { id, design };
}
const columnsOf = (t: TableDesign | null | undefined) => t?.columns.map((c) => c.name);

describe("saving a table's structure", () => {
  it("clicked twice (or ⌘S twice) while the plan is worked out: saved once, no failure shown", async () => {
    const { id, design } = await designer();
    const g = hold();
    const first = design.saveDesign(id);
    expect(design.designOf(id).saving).toBe(true);
    const second = design.saveDesign(id);
    g.open();
    expect(await second).toBe(false);
    expect(await first).toBe(true);
    expect(applies()).toHaveLength(1);
    expect(dialogs).toEqual([]);
    expect(design.designOf(id).saving).toBe(false);
    expect(columnsOf(design.designOf(id).original)).toEqual(["id", "total", "note"]);
    expect(design.isDirty(id)).toBe(false);
  });

  it("the draft can't be changed while the plan is worked out: what runs is the draft saved", async () => {
    const { id, design } = await designer();
    const g = hold();
    const saving = design.saveDesign(id);
    await tick();
    design.editDesign(id, (t) => ({ ...t, columns: [...t.columns, col("late")] }));
    design.undoDesign(id);
    design.setUsing(id, "col-total", "total::numeric");
    expect(columnsOf(design.designOf(id).draft)).toEqual(["id", "total", "note"]);
    expect(design.designOf(id).using).toEqual({});
    g.open();
    expect(await saving).toBe(true);
    const ran = applies()[0].args.request as { edited: TableDesign; using: Record<string, string> };
    expect(columnsOf(ran.edited)).toEqual(["id", "total", "note"]);
    expect(ran.using).toEqual({});
    // Afterwards the draft can be edited again.
    design.editDesign(id, (t) => ({ ...t, columns: [...t.columns, col("late")] }));
    expect(columnsOf(design.designOf(id).draft)).toEqual(["id", "total", "note", "late"]);
  });

  it("what runs is what the plan was made of, even when the draft is put back meanwhile (放弃全部改动)", async () => {
    const { id, design } = await designer();
    const g = hold();
    const saving = design.saveDesign(id);
    await tick();
    design.discardDesign(id);
    g.open();
    expect(await saving).toBe(true);
    const planOf = calls.filter((c) => c.cmd === "design_plan")[0].args.request as { edited: TableDesign };
    const ran = applies()[0].args.request as { edited: TableDesign };
    expect(columnsOf(planOf.edited)).toEqual(["id", "total", "note"]);
    expect(columnsOf(ran.edited)).toEqual(["id", "total", "note"]);
  });

  it.each([
    ["no plan (the server failed to work it out)", () => { throw { kind: "connection", message: "timed out" }; }, "ddl"],
    ["a plan with errors", () => plan({ errors: ["column note: type missing"] }), "ddl"],
    ["nothing to run", () => plan({ statements: [], changes: [] }), "columns"],
  ] as [string, () => DesignPlan, string][])("%s: no longer saving, and it can be saved afterwards", async (_name, first, section) => {
    const { id, design } = await designer();
    planned = first;
    await design.saveDesign(id);
    expect(design.designOf(id).saving).toBe(false);
    expect(design.designOf(id).section).toBe(section);
    expect(applies()).toHaveLength(0);
    design.editDesign(id, (t) => ({ ...t, comment: "edited after" }));
    expect(design.designOf(id).draft?.comment).toBe("edited after");
    planned = () => plan();
    expect(await design.saveDesign(id)).toBe(true);
    expect(applies()).toHaveLength(1);
    expect(dialogs).toEqual([]);
  });
});
