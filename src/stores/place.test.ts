// A connection pointed at another place while its tabs, results, tree and dialogs still show
// what was read before: nothing written from them reaches the new place unasked.
import { beforeEach, describe, expect, it, vi } from "vitest";

type Args = Record<string, unknown>;
type Seen = { key: string; database: string | null } | null | undefined;

const PLACES: Record<string, { key: string; database: string; label: string }> = {
  A: { key: "ka", database: "d", label: "shop · a:5432" },
  B: { key: "kb", database: "d", label: "shop · b:5432" },
};
let server = "A";
let env = "dev";
/** The rule before: what looked like a read ran unasked. */
const OLD = false;
let kind = "postgres";
let n = 0;
/** session → where it is. */
const open = new Map<string, string>();
const log: string[] = [];
const calls: { cmd: string; args: Args }[] = [];
const asked: { title: string; message: string; tone?: string; detail?: string; summary?: string | null }[] = [];
let answers: boolean[] = [];
/** Runs before a command, to change things in between. */
let before: ((cmd: string, args: Args) => void | Promise<void>) | null = null;

const idle = { status: "idle", statements: 0, startedAt: null, lost: false };
const active = { status: "active", statements: 1, startedAt: 1, lost: false };
const cfg = () => ({ id: "c1", name: "shop", kind, environment: env, host: server, savePassword: true });
const reads = (sql: string) => /^\s*(select|find|get)\b|\.find\(/i.test(sql);
const changed = () => ({ kind: "config", code: "CONNECTION_CHANGED", message: `now ${server}`, data: { to: PLACES[server] } });
/** As src-tauri/src/place.rs does it. (`from` missing: the app before this, which sent none.) */
const at = (from: Seen, where: string) => !from || (from.key === PLACES[where].key && (from.database ?? PLACES[where].database) === PLACES[where].database);

vi.mock("@/components/ui/confirm", () => ({
  confirmAction: async (o: { title: string; message: string; tone?: string; detail?: string; summary?: string | null }) => {
    asked.push({ title: o.title, message: o.message, tone: o.tone, detail: o.detail, summary: o.summary });
    return answers.shift() ?? false;
  },
  promptText: async () => "t2",
}));

vi.mock("@tauri-apps/api/core", async (original) => ({
  ...(await original<object>()),
  invoke: async (cmd: string, args: Args = {}) => {
    calls.push({ cmd, args });
    await before?.(cmd, args);
    const from = args.from as Seen;
    const sid = args.sessionId as string | undefined;
    switch (cmd) {
      case "list_connections":
        return [cfg()];
      case "connection_places":
        return { c1: PLACES[server] };
      case "typed_passwords":
        return [];
      case "connect":
        return { serverVersion: "x", databases: ["d"] };
      case "settings_get":
        return { settings: { previewBeforeSave: false, placeholders: true } };
      case "open_session": {
        if (from && !at(from, server)) throw changed();
        const s = `s${++n}`;
        open.set(s, server);
        return s;
      }
      case "list_tables":
        return [{ name: `t_of_${server}`, kind: "table" }];
      case "list_schemas":
        return [];
      case "table_op_preview":
        return { statements: ["DROP TABLE t"], notes: [] };
      case "mongo_check":
        return { method: "x", write: !reads(String(args.statement)), dangerous: false };
      case "result_edit_info":
        return { sources: [{ table: { database: "d", schema: "public", name: "t" }, key: [0], meta: { key: { kind: "primary", columns: ["id"] }, columns: [{ name: "id" }] }, certain: true }], columns: [{ source: 0, column: "id" }] };
      case "table_op_run":
        if (!at(from, server)) throw changed();
        log.push(`${cmd} on ${server}`);
        return { statements: [], elapsedMs: 1 };
    }
    if (!sid) return null;
    const where = open.get(sid);
    if (!where) throw { kind: "config", message: "session closed", code: "SESSION_NOT_FOUND" };
    switch (cmd) {
      case "table_meta":
        return { key: { kind: "primary", columns: ["id"] }, columns: [{ name: "id" }], readOnly: null };
      case "fetch_page":
        log.push(`page of ${where}`);
        return { columns: [{ name: "id" }], rows: [[where]], hasMore: false, isQuery: true, elapsedMs: 1, rowsAffected: null };
      case "count_rows":
        return 1;
      case "explain":
      case "execute":
      case "mongo_execute":
      case "redis_command": {
        const text = String(args.sql ?? args.statement ?? args.line);
        const run = args.run as Seen;
        if (run && !at(run, where)) throw changed();
        if (!at(from, where) && !(OLD && reads(text))) throw { kind: "config", code: "PLACE_ASK", message: "elsewhere", data: { to: PLACES[where] } };
        log.push(`${text} on ${where}`);
        if (cmd === "explain") return { plan: { statement: text, summary: {} }, tx: idle };
        if (cmd === "mongo_execute") return { kind: "documents", docs: ['{"_id":1}'], hasMore: false, elapsedMs: 1, place: PLACES[where], source: { database: "d", collection: "c" } };
        return { results: [{ columns: [{ name: "id" }], rows: [["1"]], hasMore: false, isQuery: reads(text), elapsedMs: 1, rowsAffected: null }], tx: args.manualCommit ? active : idle, place: PLACES[where] };
      }
      case "table_save":
      case "result_save":
      case "mongo_doc_save":
        if (!at(from, where)) throw changed();
        log.push(`${cmd} on ${where}`);
        return { tx: idle, committed: true, statements: 1, rows: [], groups: [], applied: [], elapsedMs: 1 };
    }
    return null;
  },
}));

vi.stubGlobal("window", globalThis);
const tick = () => new Promise((r) => setTimeout(r, 20));
const stores = async () => ({
  tabs: (await import("./tabs")).useTabs,
  conns: (await import("./connections")).useConnections,
});

beforeEach(async () => {
  const { tabs, conns } = await stores();
  before = null;
  server = "A";
  env = "dev";
  kind = "postgres";
  answers = [];
  for (const l of [log, calls, asked]) l.length = 0;
  open.clear();
  tabs.setState({ tabs: [], activeId: null });
  conns.setState({ configs: [], places: {}, status: {}, tables: {}, schemas: {}, databases: {}, expanded: {} });
  await conns.getState().reloadConfigs();
  conns.setState({ status: { c1: { state: "connected" } } });
});

/** What saving a connection does: its sessions are gone, the interface reads the list again. */
async function pointAt(to: string, e = env) {
  server = to;
  env = e;
  open.clear();
  await (await stores()).conns.getState().reloadConfigs();
}

const T = { database: "d", schema: "public", name: "t" };
async function tableTab() {
  const { tabs } = await stores();
  tabs.getState().openTable("c1", T);
  await tick();
  return tabs.getState().tabs[0].id;
}
async function queryTab(over: object = {}) {
  const { tabs } = await stores();
  const id = tabs.getState().newQuery({ connId: "c1", database: "d" })!;
  tabs.setState((s) => ({ tabs: s.tabs.map((t) => ({ ...t, ...over }) as typeof t) }));
  await tick();
  return id;
}
const st = (...sql: string[]) => sql.map((s, i) => ({ sql: s, from: i * 100 }));
const DELETE = { updates: {}, inserts: [], deletes: { '["5"]': [{ column: "id", value: "5" }] } } as never;

describe("a table tab", () => {
  it("saves nothing at the new place, keeps the changes, and saves them once back", async () => {
    const { tabs } = await stores();
    const id = await tableTab();
    const tab = () => tabs.getState().tabs[0] as never as Record<string, never>;
    expect(tab().result).toMatchObject({ rows: [["A"]] });
    tabs.getState().editTable(id, () => DELETE);
    await pointAt("B");
    log.length = 0;
    expect(await tabs.getState().saveEdits(id)).toBe(false);
    await tabs.getState().loadPage(id, { page: 1 });
    await tabs.getState().setSort(id, null);
    expect(log).toEqual([]);
    expect(tab()).toMatchObject({ edits: DELETE, page: 0, result: { rows: [["A"]] } });
    await pointAt("A");
    expect(await tabs.getState().saveEdits(id)).toBe(true);
    expect(log).toEqual(["table_save on A"]);
  });

  it("isn't saved to the new place even when the interface hasn't noticed the change", async () => {
    const { tabs } = await stores();
    const id = await tableTab();
    tabs.getState().editTable(id, () => DELETE);
    server = "B";
    open.clear();
    log.length = 0;
    expect(await tabs.getState().saveEdits(id)).toBe(false);
    expect(log).toEqual([]);
    expect(tabs.getState().tabs[0]).toMatchObject({ edits: DELETE });
  });

  it("takes no new changes; 刷新 says what is lost and reads the new place", async () => {
    const { tabs } = await stores();
    const id = await tableTab();
    tabs.getState().editTable(id, () => DELETE);
    await pointAt("B");
    tabs.getState().editTable(id, () => ({ updates: {}, inserts: [{ id: "x", values: {} }], deletes: {} }) as never);
    expect(tabs.getState().tabs[0]).toMatchObject({ edits: DELETE });
    await tabs.getState().refreshTable(id);
    expect(asked.at(-1)?.message).toMatch(/1.*shop · a:5432.*shop · b:5432/);
    // Nothing in the database changes: not "这一步会改动或删除数据".
    expect(asked.at(-1)?.summary).toBeNull();
    expect(tabs.getState().tabs[0]).toMatchObject({ edits: DELETE });
    answers = [true];
    await tabs.getState().refreshTable(id);
    expect(tabs.getState().tabs[0]).toMatchObject({ edits: { deletes: {} }, result: { rows: [["B"]] }, from: PLACES.B });
    tabs.getState().editTable(id, () => DELETE);
    log.length = 0;
    expect(await tabs.getState().saveEdits(id)).toBe(true);
    expect(log).toEqual(["table_save on B"]);
  });

  it("goes on as before when only the session was dropped", async () => {
    const { tabs } = await stores();
    const id = await tableTab();
    tabs.getState().editTable(id, () => DELETE);
    await pointAt("A");
    expect(await tabs.getState().saveEdits(id)).toBe(true);
    expect(asked).toEqual([]);
  });

  it("opened from something read before doesn't keep loading", async () => {
    const { tabs } = await stores();
    await pointAt("B");
    tabs.getState().openTable("c1", T, { from: PLACES.A });
    await tick();
    expect(tabs.getState().tabs[0]).toMatchObject({ loading: false, result: null });
    expect(log).toEqual([]);
    await tabs.getState().readFromNow(tabs.getState().tabs[0].id);
    expect(log).toEqual(["page of B"]);
  });
});

describe("an editor tab", () => {
  for (const commitMode of ["auto", "manual"]) {
    // Each of these may write, though it looks like a read.
    for (const sql of ["SELECT wipe()", "SELECT * FROM a_view_calling_wipe", "EXPLAIN ANALYZE SELECT f()", "select 1", "update a set x=1 where id=1"]) {
      it(`asks before the first run, then no more (${commitMode}): ${sql}`, async () => {
        const { tabs } = await stores();
        const id = await queryTab({ commitMode });
        if (commitMode === "auto") await tabs.getState().run(id, st(sql));
        expect(asked).toEqual([]);
        await pointAt("B");
        log.length = 0;
        await tabs.getState().run(id, st(sql));
        expect(asked).toHaveLength(1);
        expect(asked[0].message).toContain("shop · b:5432");
        expect(log).toEqual([]);
        expect(tabs.getState().tabs[0]).toMatchObject({ error: { cancelled: true }, running: false });
        answers = [true];
        await tabs.getState().run(id, st(sql));
        await tabs.getState().run(id, st(sql));
        expect(asked).toHaveLength(2);
        expect(log).toEqual([`${sql} on B`, `${sql} on B`]);
      });
    }
  }

  it("a run of several asks once, at its start", async () => {
    const { tabs } = await stores();
    const id = await queryTab();
    await pointAt("B");
    const run = st("select 1", "update a set x=1 where id=1", "select 2");
    await tabs.getState().run(id, run);
    expect(asked).toHaveLength(1);
    expect(asked[0].message).toContain("3");
    expect(log).toEqual([]);
    answers = [true];
    await tabs.getState().run(id, run);
    expect(asked).toHaveLength(2);
    expect(log).toHaveLength(3);
  });

  it("the question shows every statement, also after a long one", async () => {
    const { tabs } = await stores();
    const id = await queryTab();
    await pointAt("B");
    const long = `select ${"a, ".repeat(400)}b from t`;
    await tabs.getState().run(id, st(long, "delete from orders"));
    expect(asked[0].detail).toBe(`${long}\n\ndelete from orders`);
    expect(asked[0].message).not.toContain("没有显示");
    // Too much to read: cut, and how many are missing is said above.
    const huge = `select '${"x".repeat(30_000)}'`;
    await tabs.getState().run(id, st(huge, "delete from orders", "delete from items"));
    expect(asked[1].detail!.length).toBeLessThan(20_010);
    expect(asked[1].message).toContain("只显示前 20,000 个字，后面还有 2 条语句没有显示。");
    await tabs.getState().run(id, st("select 1", huge));
    expect(asked[2].message).toContain("只显示前 20,000 个字，后面的没有显示。");
  });

  it("the menu's import, SQL file, test data and design opened from a tab keep its place", async () => {
    const { tabs } = await stores();
    const { useConnections } = await import("./connections");
    const { runDatagenCommand, runTransferCommand, useTransfers } = await import("./transfers");
    const { openDesigner } = await import("@/lib/commands");
    const id = await queryTab();
    await pointAt("B");
    useConnections.setState({ selected: null, status: { c1: { state: "connected" } } } as never);
    const all = () => {
      runTransferCommand("run_sql_file");
      runTransferCommand("import_data");
      runDatagenCommand();
      openDesigner(true);
      const t = useTransfers.getState();
      return [t.sqlFileTarget, t.importTarget, t.datagenTarget, tabs.getState().tabs.at(-1)].map((x) => (x as { from?: { key: string } }).from?.key);
    };
    expect(all()).toEqual(["ka", "ka", "ka", "ka"]);
    // Once the tab was confirmed for B, they are for B.
    tabs.setState({ activeId: id });
    answers = [true];
    await tabs.getState().run(id, st("select 1"));
    expect(all()).toEqual(["kb", "kb", "kb", "kb"]);
  });

  for (const mode of ["estimate", "analyze"] as const) {
    it(`a plan asks too (${mode})`, async () => {
      const { explainQuery } = await import("@/components/explain/run");
      const id = await queryTab({ sql: "SELECT wipe()" });
      await pointAt("B");
      await explainQuery(id, mode, st("SELECT wipe()"));
      expect(asked).toHaveLength(1);
      expect(log).toEqual([]);
      answers = [true];
      await explainQuery(id, mode, st("SELECT wipe()"));
      await explainQuery(id, mode, st("SELECT wipe()"));
      expect(asked).toHaveLength(2);
      expect(log).toHaveLength(2);
    });
  }

  it("exporting all rows of a result names the place it was read at", async () => {
    const { tabs } = await stores();
    const { queryExport } = await import("./transfers");
    const id = await queryTab();
    await tabs.getState().run(id, st("SELECT wipe()"));
    await pointAt("B");
    const t = tabs.getState().tabs[0] as never as { results: never[] };
    expect(queryExport(t as never, t.results[0])).toMatchObject({ from: { key: "ka" } });
  });

  it("changed half-way: the next statement doesn't run, and what ran is said", async () => {
    const { tabs } = await stores();
    const id = await queryTab();
    before = (cmd, a) => {
      if (cmd === "execute" && a.sql === "select 3") {
        server = "B";
        open.clear();
        before = null;
      }
    };
    await tabs.getState().run(id, st("update a set x=1 where id=1", "select 2", "select 3", "update a set x=4 where id=1"));
    expect(log).toEqual(["update a set x=1 where id=1 on A", "select 2 on A"]);
    const t = tabs.getState().tabs[0] as never as { error: { message: string }; pending: unknown };
    expect(t.error.message).toMatch(/shop · b:5432/);
    expect(t.error.message).toMatch(/2.*shop · a:5432|shop · a:5432.*2/);
    expect(t.pending).toBeNull();
  });

  it("the question about the place doesn't replace the one for production", async () => {
    const { tabs } = await stores();
    const id = await queryTab();
    // Changed to a production server without the interface knowing yet.
    server = "B";
    env = "prod";
    open.clear();
    answers = [true];
    await tabs.getState().run(id, st("delete from a"));
    expect(asked).toHaveLength(2);
    expect(asked[0].message).toContain("shop · b:5432");
    expect(asked[1].tone).toBe("prod");
    expect(log).toEqual([]);
    answers = [true, true];
    asked.length = 0;
    await tabs.getState().run(id, st("delete from a"));
    expect(asked).toHaveLength(2);
    expect(log).toEqual(["delete from a on B"]);
  });

  it("results read before are only to look at", async () => {
    const { tabs, conns } = await stores();
    const { PlaceBanner, oldResult } = await import("@/components/tabs/PlaceBanner");
    expect(PlaceBanner).toBeTruthy();
    const id = await queryTab();
    await tabs.getState().run(id, st("select id from t"));
    await tick();
    const tab = () => tabs.getState().tabs[0];
    expect(oldResult(tab(), conns.getState().places.c1)).toBeUndefined();
    tabs.getState().editResult(id, 0, () => [DELETE]);
    expect(tab()).toMatchObject({ resultEdits: [{ edits: [DELETE] }] });
    await pointAt("B");
    expect(oldResult(tab(), conns.getState().places.c1)).toEqual(PLACES.A);
    log.length = 0;
    expect(await tabs.getState().saveEdits(id)).toBe(false);
    expect(log).toEqual([]);
    expect(tab()).toMatchObject({ resultEdits: [{ edits: [DELETE] }], saveError: { message: expect.any(String) } });
    tabs.getState().editResult(id, 0, () => [{ ...(DELETE as object), inserts: [{ id: "x", values: {} }] } as never]);
    expect(tab()).toMatchObject({ resultEdits: [{ edits: [DELETE] }] });
    await pointAt("A");
    expect(await tabs.getState().saveEdits(id)).toBe(true);
    expect(log).toEqual(["result_save on A"]);
  });

  it("text brought from elsewhere is asked about although the connection never changed", async () => {
    const { tabs } = await stores();
    const { UNKNOWN_PLACE } = await import("@/lib/place");
    const id = tabs.getState().newQuery({ connId: "c1", database: "d", from: UNKNOWN_PLACE })!;
    await tick();
    await tabs.getState().run(id, st("create index i on t (id)"));
    expect(asked).toHaveLength(1);
    expect(log).toEqual([]);
  });
});

describe("MongoDB", () => {
  it("statements ask, old documents can't be saved", async () => {
    kind = "mongodb";
    const { tabs, conns } = await stores();
    await conns.getState().reloadConfigs();
    const docs = await import("./docEdits");
    const id = tabs.getState().newQuery({ connId: "c1", database: "d" })!;
    await tabs.getState().runMongo(id, [{ text: "db.c.find({})", from: 0 }]);
    const key = docs.resultKey(id, 0);
    docs.ensureList(key, id, { database: "d", collection: "c" });
    const { deleteDocs } = await import("@/lib/docEdit");
    docs.editDocs(key, (e) => deleteDocs(e, ['{"_id":1}']));
    await pointAt("B");
    log.length = 0;
    expect(await docs.saveDocs(key)).toBe(false);
    expect(log).toEqual([]);
    expect(tabs.getState().tabs[0]).toMatchObject({ unsaved: 1 });
    docs.discardDocs(key);
    for (const text of ["db.c.find({})", "db.c.deleteMany({a:1})"]) {
      asked.length = 0;
      await tabs.getState().runMongo(id, [{ text, from: 0 }]);
      expect(asked).toHaveLength(1);
      expect(log).toEqual([]);
    }
    answers = [true];
    await tabs.getState().runMongo(id, [{ text: "db.c.deleteMany({a:1})", from: 0 }]);
    expect(log).toEqual(["db.c.deleteMany({a:1}) on B"]);
  });
});

describe("the sidebar", () => {
  it("drops the tree in the same step the place changes", async () => {
    const { conns } = await stores();
    await conns.getState().expandDatabase("c1", "d");
    expect(JSON.stringify(conns.getState().tables)).toContain("t_of_A");
    await pointAt("B");
    expect(conns.getState().tables).toEqual({});
    expect(conns.getState().status.c1.state).toBe("idle");
  });

  it("a list read while the place changed isn't shown as the new place's", async () => {
    const { conns } = await stores();
    before = async (cmd) => {
      if (cmd !== "list_tables") return;
      before = null;
      await pointAt("B");
      server = "A"; // the answer that was under way is still A's
    };
    await conns.getState().expandDatabase("c1", "d");
    expect(conns.getState().tables).toEqual({});
  });

  it("stays when only something else about the connection changed", async () => {
    const { conns } = await stores();
    await conns.getState().expandDatabase("c1", "d");
    await conns.getState().reloadConfigs();
    expect(conns.getState().status.c1.state).toBe("connected");
    expect(JSON.stringify(conns.getState().tables)).toContain("t_of_A");
  });

  it("a table operation runs where its table was listed, or not at all", async () => {
    const { runTableOp } = await import("./tableOps");
    before = (cmd) => {
      // Changed while the question is open.
      if (cmd === "table_op_run") server = "B";
    };
    answers = [true, true];
    await runTableOp("c1", T, "drop");
    expect(calls.some((c) => c.cmd === "table_op_run")).toBe(true);
    expect(log).toEqual([]);
  });

  it("dialogs that write keep the place they were opened for", async () => {
    const { useTransfers } = await import("./transfers");
    useTransfers.getState().openImport({ connId: "c1", database: "d", schema: null });
    useTransfers.getState().openDatagen({ kind: "redis", connId: "c1", db: 0 });
    await pointAt("B");
    expect(useTransfers.getState().importTarget).toMatchObject({ from: PLACES.A });
    expect(useTransfers.getState().datagenTarget).toMatchObject({ from: PLACES.A });
    useTransfers.getState().openImport({ connId: "c1", database: "d", schema: null, from: PLACES.A });
    expect(useTransfers.getState().importTarget).toMatchObject({ from: PLACES.A });
  });
});
